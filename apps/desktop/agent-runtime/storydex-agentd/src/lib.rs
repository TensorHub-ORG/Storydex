#![recursion_limit = "512"]

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header;
use axum::http::{HeaderName, Method};
use axum::middleware;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::routing::patch;
use axum::routing::post;
use chrono::Utc;
use coomi_engine::ReasoningEffort;
use coomi_services::ProviderKind;
use coomi_services::ProviderRegistry;
use coomi_services::ReasoningCapability;
use coomi_services::ReasoningCapabilitySource;
use coomi_services::ReasoningControlMode;
use coomi_services::ReasoningLevelCapability;
use coomi_services::ReasoningRequestPlan;
use coomi_services::ReasoningSupport;
use coomi_services::ReasoningWireField;
use coomi_services::reasoning_capability_best_effort;
use coomi_services::reasoning_request_plan_best_effort;
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

mod agent_control;
mod auth;
pub(crate) mod chat;
mod execution;
mod feedback;
mod followup;
mod help;
#[cfg(test)]
mod length_tier_calibration;
mod presets;
mod project;
mod replacement;
mod story;
mod story_context;
mod story_continuity;
mod story_craft;
mod story_generation;
mod system;
mod workspace;

pub const API_PROTOCOL_VERSION: u32 = 1;
pub const SERVICE_NAME: &str = "storydex-agentd";
pub const API_SERVICE_NAME: &str = "Storydex Backend";
pub const COOMI_RUNTIME_NAME: &str = "storydex-coomi-rs";

pub fn default_storydex_home() -> PathBuf {
    if let Ok(configured) = std::env::var("STORYDEX_COOMI_HOME") {
        let configured = configured.trim();
        if !configured.is_empty() {
            return PathBuf::from(configured);
        }
    }
    dirs::home_dir()
        .map(|home| home.join(".storydex").join(".coomi"))
        .unwrap_or_else(|| PathBuf::from(".storydex").join(".coomi"))
}

#[derive(Clone, Default)]
pub struct TaskRegistry {
    active: Arc<AtomicUsize>,
}

impl TaskRegistry {
    pub fn begin(&self) -> TaskGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        TaskGuard {
            active: Arc::clone(&self.active),
        }
    }

    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    async fn wait_for_empty(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            while self.active_count() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }
}

pub struct TaskGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
pub struct AppState {
    token: Arc<str>,
    coomi_home: Arc<PathBuf>,
    bridge_path: Arc<PathBuf>,
    feedback_url: Arc<str>,
    refactor_root: Option<Arc<PathBuf>>,
    current_workspace: Arc<RwLock<Option<WorkspaceSelection>>>,
    replay_fixture: Option<Arc<PathBuf>>,
    started_at: Instant,
    shutdown: CancellationToken,
    tasks: TaskRegistry,
    executions: execution::ExecutionRegistry,
    followups: followup::FollowupStore,
    auth: auth::AuthService,
}

#[derive(Clone)]
struct WorkspaceSelection {
    path: PathBuf,
    opened_at: String,
}

impl AppState {
    pub fn new(token: impl Into<String>) -> anyhow::Result<Self> {
        Self::with_home(token, default_storydex_home())
    }

    pub fn with_home(
        token: impl Into<String>,
        coomi_home: impl Into<PathBuf>,
    ) -> anyhow::Result<Self> {
        Self::with_paths(
            token,
            coomi_home,
            default_bridge_path(),
            configured_refactor_root(),
            configured_replay_fixture(),
        )
    }

    pub fn with_paths(
        token: impl Into<String>,
        coomi_home: impl Into<PathBuf>,
        bridge_path: impl Into<PathBuf>,
        refactor_root: Option<PathBuf>,
        replay_fixture: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        Self::with_paths_internal(
            token,
            coomi_home,
            bridge_path,
            refactor_root,
            replay_fixture,
            auth::AuthKeyMode::Platform,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_paths_internal(
        token: impl Into<String>,
        coomi_home: impl Into<PathBuf>,
        bridge_path: impl Into<PathBuf>,
        refactor_root: Option<PathBuf>,
        replay_fixture: Option<PathBuf>,
        auth_key_mode: auth::AuthKeyMode,
        account_base_url: Option<&str>,
        feedback_url: Option<&str>,
    ) -> anyhow::Result<Self> {
        let token = token.into();
        anyhow::ensure!(!token.trim().is_empty(), "agentd token must not be empty");
        let coomi_home = coomi_home.into();
        anyhow::ensure!(
            !coomi_home.as_os_str().is_empty(),
            "Storydex Coomi home must not be empty"
        );
        let bridge_path = bridge_path.into();
        anyhow::ensure!(
            !bridge_path.as_os_str().is_empty(),
            "Storydex Coomi bridge path must not be empty"
        );
        let refactor_root = refactor_root
            .map(|path| path.canonicalize().unwrap_or(path))
            .map(Arc::new);
        let current_workspace = refactor_root.as_ref().and_then(|root| {
            root.is_dir().then(|| WorkspaceSelection {
                path: root.as_ref().clone(),
                opened_at: Utc::now().to_rfc3339(),
            })
        });
        let replay_fixture = replay_fixture.map(Arc::new);
        let auth = auth::AuthService::new(&coomi_home, auth_key_mode, account_base_url)?;
        let feedback_url = feedback_url
            .map(str::to_owned)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                std::env::var("STORYDEX_FEEDBACK_URL")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or_else(|| feedback::FEEDBACK_DEFAULT_URL.to_owned());
        Ok(Self {
            token: Arc::from(token),
            coomi_home: Arc::new(coomi_home),
            bridge_path: Arc::new(bridge_path),
            feedback_url: Arc::from(feedback_url),
            refactor_root,
            current_workspace: Arc::new(RwLock::new(current_workspace)),
            replay_fixture,
            started_at: Instant::now(),
            shutdown: CancellationToken::new(),
            tasks: TaskRegistry::default(),
            executions: execution::ExecutionRegistry::default(),
            followups: followup::FollowupStore::default(),
            auth,
        })
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn with_paths_and_account_base(
        token: impl Into<String>,
        coomi_home: impl Into<PathBuf>,
        bridge_path: impl Into<PathBuf>,
        refactor_root: Option<PathBuf>,
        replay_fixture: Option<PathBuf>,
        account_base_url: &str,
    ) -> anyhow::Result<Self> {
        Self::with_paths_internal(
            token,
            coomi_home,
            bridge_path,
            refactor_root,
            replay_fixture,
            auth::AuthKeyMode::Local,
            Some(account_base_url),
            None,
        )
    }

    #[cfg(test)]
    fn with_paths_and_feedback_url(
        token: impl Into<String>,
        coomi_home: impl Into<PathBuf>,
        bridge_path: impl Into<PathBuf>,
        refactor_root: Option<PathBuf>,
        replay_fixture: Option<PathBuf>,
        feedback_url: &str,
    ) -> anyhow::Result<Self> {
        Self::with_paths_internal(
            token,
            coomi_home,
            bridge_path,
            refactor_root,
            replay_fixture,
            auth::AuthKeyMode::Platform,
            None,
            Some(feedback_url),
        )
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub fn task_registry(&self) -> TaskRegistry {
        self.tasks.clone()
    }

    pub(crate) fn execution_registry(&self) -> execution::ExecutionRegistry {
        self.executions.clone()
    }

    pub(crate) fn followup_store(&self) -> followup::FollowupStore {
        self.followups.clone()
    }

    pub(crate) fn auth_service(&self) -> auth::AuthService {
        self.auth.clone()
    }

    pub fn coomi_home(&self) -> &Path {
        self.coomi_home.as_path()
    }

    pub fn bridge_path(&self) -> &Path {
        self.bridge_path.as_path()
    }

    pub(crate) fn feedback_url(&self) -> &str {
        self.feedback_url.as_ref()
    }

    pub fn refactor_root(&self) -> Option<&Path> {
        self.refactor_root.as_deref().map(|path| path.as_path())
    }

    pub(crate) fn current_workspace(&self) -> Option<PathBuf> {
        self.current_workspace
            .read()
            .ok()
            .and_then(|selection| selection.as_ref().map(|current| current.path.clone()))
    }

    pub(crate) fn current_workspace_opened_at(&self) -> Option<String> {
        self.current_workspace
            .read()
            .ok()
            .and_then(|selection| selection.as_ref().map(|current| current.opened_at.clone()))
    }

    pub(crate) fn select_workspace(&self, path: PathBuf) -> anyhow::Result<()> {
        let mut selection = self
            .current_workspace
            .write()
            .map_err(|_| anyhow::anyhow!("current workspace state lock is poisoned"))?;
        *selection = Some(WorkspaceSelection {
            path,
            opened_at: Utc::now().to_rfc3339(),
        });
        Ok(())
    }

    pub fn replay_fixture(&self) -> Option<&Path> {
        self.replay_fixture.as_deref().map(|path| path.as_path())
    }
}

pub fn default_bridge_path() -> PathBuf {
    if let Ok(configured) = std::env::var("STORYDEX_COOMI_BRIDGE") {
        let configured = configured.trim();
        if !configured.is_empty() {
            return PathBuf::from(configured);
        }
    }
    let filename = if cfg!(windows) {
        "storydex-coomi-bridge.exe"
    } else {
        "storydex-coomi-bridge"
    };
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join(filename)))
        .unwrap_or_else(|| PathBuf::from(filename))
}

fn configured_refactor_root() -> Option<PathBuf> {
    std::env::var("STORYDEX_AGENTD_REFACTOR_ROOT")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn configured_replay_fixture() -> Option<PathBuf> {
    std::env::var("STORYDEX_AGENT_PROVIDER_REPLAY_FIXTURE")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApiTrace {
    trace_id: String,
    duration_ms: u128,
    tool_calls: u32,
    llm_calls: u32,
}

impl ApiTrace {
    fn new(started_at: Instant) -> Self {
        Self {
            trace_id: Uuid::new_v4().to_string(),
            duration_ms: started_at.elapsed().as_millis(),
            tool_calls: 0,
            llm_calls: 0,
        }
    }
}

#[derive(Serialize)]
struct ApiError {
    code: String,
    message: String,
    details: Option<Value>,
}

#[derive(Serialize)]
struct ApiEnvelope<T>
where
    T: Serialize,
{
    ok: bool,
    data: Option<T>,
    error: Option<ApiError>,
    trace: ApiTrace,
    audit: Vec<Value>,
}

impl<T> ApiEnvelope<T>
where
    T: Serialize,
{
    fn success(data: T, started_at: Instant) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
            trace: ApiTrace::new(started_at),
            audit: Vec::new(),
        }
    }

    fn with_audit(mut self, audit: Vec<Value>) -> Self {
        self.audit = audit;
        self
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthData {
    status: &'static str,
    service: &'static str,
    time: String,
    runtime: &'static str,
    version: &'static str,
    protocol_version: u32,
    active_tasks: usize,
    uptime_ms: u128,
    workspace_root: String,
    storydex_root: String,
    project_name: String,
    has_storydex_config: bool,
    requires_initialization: bool,
    missing_directories: Vec<String>,
    frontend_static_mode: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionData {
    runtime: &'static str,
    version: &'static str,
    protocol_version: u32,
}

#[derive(Serialize)]
struct ShutdownData {
    status: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProviderChoiceData {
    selector: String,
    provider_id: String,
    provider_display: String,
    model: String,
    is_fast: bool,
    reasoning_capability: ReasoningCapabilityData,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReasoningCapabilityData {
    support: ReasoningSupport,
    levels: Vec<ReasoningLevelCapability>,
    source: ReasoningCapabilitySource,
    prompt_fallback: bool,
    route_sensitive: bool,
    fallback_reason: String,
}

impl From<ReasoningCapability> for ReasoningCapabilityData {
    fn from(value: ReasoningCapability) -> Self {
        Self {
            support: value.support,
            levels: value.levels,
            source: value.source,
            prompt_fallback: value.prompt_fallback,
            route_sensitive: value.route_sensitive,
            fallback_reason: value.fallback_reason.unwrap_or_default(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReasoningRequestPlanData {
    requested: ReasoningEffort,
    control: ReasoningControlMode,
    sent: bool,
    prompt_applied: bool,
    wire_fields: Vec<ReasoningWireField>,
    support: ReasoningSupport,
    source: ReasoningCapabilitySource,
    route_sensitive: bool,
    fallback_reason: String,
}

impl From<ReasoningRequestPlan> for ReasoningRequestPlanData {
    fn from(value: ReasoningRequestPlan) -> Self {
        Self {
            requested: value.requested,
            control: value.control,
            sent: value.sent,
            prompt_applied: value.prompt_applied,
            wire_fields: value.wire_fields,
            support: value.support,
            source: value.source,
            route_sensitive: value.route_sensitive,
            fallback_reason: value.fallback_reason.unwrap_or_default(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CoomiStatusData {
    runtime: &'static str,
    installed: bool,
    home: String,
    config_path: String,
    sessions_path: String,
    provider_id: String,
    provider_type: &'static str,
    model: String,
    display: String,
    reasoning_capability: ReasoningCapabilityData,
    reasoning_request_plan: ReasoningRequestPlanData,
    models: Vec<ProviderChoiceData>,
    provider_capabilities: coomi_engine::ModelCapabilities,
}

fn provider_kind_name(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::OpenAiCompatible => "openai_compatible",
        ProviderKind::OpenAiResponses => "openai_responses",
        ProviderKind::AnthropicMessages => "anthropic_messages",
        ProviderKind::GeminiNative => "gemini_native",
    }
}

fn read_coomi_status(home: &Path) -> anyhow::Result<CoomiStatusData> {
    let config_path = home.join("config").join("providers.json");
    let registry = ProviderRegistry::load(&config_path).map_err(|error| {
        anyhow::anyhow!("unable to load Storydex Coomi provider configuration: {error:#}")
    })?;
    let active = registry.resolve(None)?;
    let models = registry
        .choices()
        .into_iter()
        .map(|choice| -> anyhow::Result<ProviderChoiceData> {
            let config = registry.resolve(Some(&choice.selector))?;
            Ok(ProviderChoiceData {
                selector: choice.selector,
                provider_id: choice.provider_id,
                provider_display: choice.provider_display,
                model: choice.model.clone(),
                is_fast: choice.is_fast,
                reasoning_capability: reasoning_capability_best_effort(&config, &choice.model)
                    .into(),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(CoomiStatusData {
        runtime: COOMI_RUNTIME_NAME,
        installed: true,
        home: home.display().to_string(),
        config_path: config_path.display().to_string(),
        sessions_path: home.join("sessions").display().to_string(),
        provider_id: active.id.clone(),
        provider_type: provider_kind_name(active.kind),
        model: active.model.clone(),
        display: active.display.clone(),
        reasoning_capability: reasoning_capability_best_effort(&active, &active.model).into(),
        reasoning_request_plan: reasoning_request_plan_best_effort(
            &active,
            &active.model,
            ReasoningEffort::Auto,
            Some(active.capabilities.max_output_tokens),
        )
        .into(),
        models,
        provider_capabilities: active.capabilities.clone(),
    })
}

pub(crate) fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    error_response_with_details(status, code, message, None)
}

pub(crate) fn error_response_with_details(
    status: StatusCode,
    code: &str,
    message: &str,
    details: Option<Value>,
) -> Response {
    let envelope = ApiEnvelope::<Value> {
        ok: false,
        data: None,
        error: Some(ApiError {
            code: code.to_owned(),
            message: message.to_owned(),
            details,
        }),
        trace: ApiTrace::new(Instant::now()),
        audit: Vec::new(),
    };
    (status, Json(envelope)).into_response()
}

async fn auth_layer(State(state): State<AppState>, request: Request<Body>, next: Next) -> Response {
    if request.uri().path() == "/api/v1/sys/health" || request.method() == Method::OPTIONS {
        return next.run(request).await;
    }
    let bearer_authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| value == state.token.as_ref());
    let runtime_authorized = request
        .headers()
        .get("x-storydex-runtime-token")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == state.token.as_ref());
    let is_account_route = request.uri().path().starts_with("/api/v1/auth/");
    let authorized = if is_account_route {
        runtime_authorized
    } else {
        runtime_authorized || bearer_authorized
    };
    if authorized {
        next.run(request).await
    } else {
        error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Missing or invalid Storydex Agent access token.",
        )
    }
}

fn cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::ACCEPT,
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("x-storydex-runtime-token"),
            HeaderName::from_static("x-trace-id"),
        ])
}

async fn health(State(state): State<AppState>) -> Json<ApiEnvelope<HealthData>> {
    let started_at = Instant::now();
    let workspace = state.current_workspace();
    let workspace_root = workspace
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let storydex_root = workspace
        .as_ref()
        .map(|path| path.join(".storydex").display().to_string())
        .unwrap_or_default();
    let project_name = workspace
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_owned();
    let has_storydex_config = workspace
        .as_ref()
        .is_some_and(|path| path.join(".storydex").is_dir());
    Json(ApiEnvelope::success(
        HealthData {
            status: "ok",
            service: API_SERVICE_NAME,
            time: Utc::now().to_rfc3339(),
            runtime: SERVICE_NAME,
            version: env!("CARGO_PKG_VERSION"),
            protocol_version: API_PROTOCOL_VERSION,
            active_tasks: state.tasks.active_count(),
            uptime_ms: state.started_at.elapsed().as_millis(),
            workspace_root,
            storydex_root,
            project_name,
            has_storydex_config,
            requires_initialization: workspace.is_some() && !has_storydex_config,
            missing_directories: Vec::new(),
            frontend_static_mode: false,
        },
        started_at,
    ))
}

async fn version() -> Json<ApiEnvelope<VersionData>> {
    let started_at = Instant::now();
    Json(ApiEnvelope::success(
        VersionData {
            runtime: SERVICE_NAME,
            version: env!("CARGO_PKG_VERSION"),
            protocol_version: API_PROTOCOL_VERSION,
        },
        started_at,
    ))
}

async fn shutdown(State(state): State<AppState>) -> Json<ApiEnvelope<ShutdownData>> {
    let started_at = Instant::now();
    state.shutdown.cancel();
    Json(ApiEnvelope::success(
        ShutdownData { status: "stopping" },
        started_at,
    ))
}

async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not_found", "Route not found.")
}

async fn method_not_allowed() -> Response {
    error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "Method not allowed for this route.",
    )
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/v1/sys/health", get(health))
        .route("/api/v1/sys/version", get(version))
        .route("/api/v1/sys/shutdown", post(shutdown))
        .route("/api/v1/auth/register", post(auth::register))
        .route("/api/v1/auth/login", post(auth::login))
        .route("/api/v1/auth/session", get(auth::session))
        .route("/api/v1/auth/me", get(auth::current_account))
        .route("/api/v1/auth/account-summary", get(auth::account_summary))
        .route(
            "/api/v1/auth/profile",
            axum::routing::put(auth::update_profile),
        )
        .route(
            "/api/v1/auth/password",
            axum::routing::put(auth::update_password),
        )
        .route("/api/v1/auth/logout", post(auth::logout))
        .route(
            "/api/v1/auth/check-username/{username}",
            get(auth::check_username),
        )
        .route(
            "/api/v1/agent/coomi/status",
            get(agent_control::coomi_status),
        )
        .route("/api/v1/agent/chat", post(agent_control::chat))
        .route(
            "/api/v1/agent/clear-conversation",
            post(agent_control::clear_conversation),
        )
        .route(
            "/api/v1/agent/coomi/config",
            get(agent_control::read_config).put(agent_control::update_config),
        )
        .route(
            "/api/v1/agent/coomi/models",
            post(agent_control::list_models),
        )
        .route(
            "/api/v1/agent/coomi/permission/cycle",
            post(agent_control::cycle_permission),
        )
        .route(
            "/api/v1/agent/coomi/permission",
            post(agent_control::set_permission),
        )
        .route(
            "/api/v1/agent/coomi/plan-mode",
            post(agent_control::set_plan_mode),
        )
        .route(
            "/api/v1/agent/executions/rollback-latest",
            post(agent_control::rollback_latest),
        )
        .route("/api/v1/agent/history", get(agent_control::history))
        .route(
            "/api/v1/agent/runs/{trace_id}/commit",
            post(agent_control::commit_run),
        )
        .route(
            "/api/v1/agent/runs/{trace_id}/diff",
            get(agent_control::diff_run),
        )
        .route(
            "/api/v1/agent/sessions/delete",
            post(agent_control::delete_session),
        )
        .route("/api/v1/agent/sessions", get(agent_control::sessions))
        .route("/api/v1/sys/bootstrap", get(system::bootstrap))
        .route(
            "/api/v1/sys/ui-preferences",
            get(system::ui_preferences).put(system::update_ui_preferences),
        )
        .route(
            "/api/v1/sys/agent-settings",
            get(system::agent_settings).put(system::update_agent_settings),
        )
        .route("/api/v1/sys/feedback", post(feedback::submit_feedback))
        .route(
            "/api/v1/sys/feedback/tool-analysis",
            post(feedback::analyze_tool_failures),
        )
        .route("/api/v1/help/guide", get(help::guide))
        .route("/api/v1/help/prompts", get(help::prompts))
        .route(
            "/api/v1/help/prompts/custom",
            post(help::create_custom_prompt),
        )
        .route(
            "/api/v1/help/prompts/custom/{prompt_id}",
            axum::routing::put(help::update_custom_prompt),
        )
        .route("/api/v1/presets/list", get(presets::list))
        .route("/api/v1/presets/_schema", get(presets::schema))
        .route("/api/v1/presets/import/sillytavern", post(presets::import))
        .route(
            "/api/v1/presets/import/preview",
            post(presets::preview_import),
        )
        .route("/api/v1/presets/active", get(presets::active))
        .route(
            "/api/v1/presets/{*path}",
            get(presets::dispatch)
                .post(presets::dispatch)
                .put(presets::dispatch)
                .patch(presets::dispatch),
        )
        .route("/api/v1/workspace/tree", get(workspace::workspace_tree))
        .route("/api/v1/workspace/project", get(workspace::current_project))
        .route(
            "/api/v1/workspace/project/open",
            post(workspace::open_project),
        )
        .route(
            "/api/v1/workspace/project/create",
            post(workspace::create_project),
        )
        .route(
            "/api/v1/workspace/project/initialize",
            post(workspace::initialize_project),
        )
        .route("/api/v1/file/read", post(workspace::read_file))
        .route("/api/v1/file/window", post(workspace::read_file_window))
        .route(
            "/api/v1/file/write",
            post(workspace::write_file).layer(axum::extract::DefaultBodyLimit::max(
                workspace::FILE_WRITE_BODY_LIMIT,
            )),
        )
        .route(
            "/api/v1/workspace/file/create",
            post(workspace::create_file),
        )
        .route(
            "/api/v1/workspace/directory/create",
            post(workspace::create_directory),
        )
        .route(
            "/api/v1/workspace/files/import",
            post(workspace::import_files),
        )
        .route(
            "/api/v1/workspace/path/rename",
            post(workspace::rename_path),
        )
        .route(
            "/api/v1/workspace/path/delete",
            post(workspace::delete_path),
        )
        .route("/api/v1/workspace/path/copy", post(workspace::copy_path))
        .route("/api/v1/workspace/path/move", post(workspace::move_path))
        .route(
            "/api/v1/workspace/search",
            post(workspace::search_workspace),
        )
        .route(
            "/api/v1/workspace/diagnostics",
            post(workspace::workspace_diagnostics),
        )
        .route(
            "/api/v1/workspace/diagnostics/fix",
            post(workspace::apply_diagnostic_fix),
        )
        .route("/api/v1/story/chapters", get(story::story_chapters))
        .route(
            "/api/v1/story/current-state",
            get(story::story_current_state),
        )
        .route(
            "/api/v1/story/snapshots/latest",
            get(story::latest_snapshot),
        )
        .route(
            "/api/v1/workspace/story/settings",
            get(story::story_settings).put(story::update_story_settings),
        )
        .route(
            "/api/v1/workspace/story/templates/chapters",
            get(story::chapter_templates),
        )
        .route(
            "/api/v1/story/templates/chapters",
            get(story::chapter_templates),
        )
        .route(
            "/api/v1/workspace/story/chapters/completion",
            axum::routing::put(story::update_chapter_completion),
        )
        .route("/api/v1/workspace/git/summary", get(project::git_summary))
        .route("/api/v1/workspace/git/diff", get(project::git_diff))
        .route("/api/v1/workspace/git/init", post(project::git_init))
        .route(
            "/api/v1/workspace/git/branches",
            get(project::git_branches).post(project::git_create_branch),
        )
        .route(
            "/api/v1/workspace/git/checkout",
            post(project::git_checkout),
        )
        .route("/api/v1/workspace/git/commit", post(project::git_commit))
        .route("/api/v1/workspace/git/restore", post(project::git_restore))
        .route("/api/v1/workspace/git/timeline", get(project::git_timeline))
        .route("/api/v1/workspace/git/jump", post(project::git_jump))
        .route(
            "/api/v1/workspace/git/commit-diff",
            get(project::git_commit_diff),
        )
        .route(
            "/api/v1/workspace/git/worldlines",
            post(project::git_worldline_create),
        )
        .route(
            "/api/v1/workspace/git/worldlines/rename",
            post(project::git_worldline_rename),
        )
        .route(
            "/api/v1/workspace/git/worldlines/delete",
            post(project::git_worldline_delete),
        )
        .route("/api/v1/story/wiki", get(project::wiki_read))
        .route(
            "/api/v1/story/evolution-snapshot",
            get(story::evolution_snapshot),
        )
        .route("/api/v1/story/wiki/projection", post(project::wiki_write))
        .route("/api/v1/story/wiki/sync", post(project::wiki_sync))
        .route("/api/v1/story/wiki/rebuild", post(project::wiki_rebuild))
        .route("/api/v1/story/wiki/graph", get(project::wiki_graph))
        .route(
            "/api/v1/story/wiki/relations/review",
            get(project::wiki_relation_review),
        )
        .route(
            "/api/v1/story/wiki/relations/{id}/confirm",
            post(project::wiki_relation_confirm),
        )
        .route(
            "/api/v1/story/wiki/relations/{id}/reject",
            post(project::wiki_relation_reject),
        )
        .route(
            "/api/v1/agent/followups",
            get(chat::list_followups).post(chat::enqueue_followup),
        )
        .route(
            "/api/v1/agent/followups/resume",
            post(chat::resume_followups),
        )
        .route(
            "/api/v1/agent/followups/{message_id}/steer",
            post(chat::steer_followup),
        )
        .route(
            "/api/v1/agent/followups/{message_id}",
            patch(chat::update_followup).delete(chat::delete_followup),
        )
        .route("/api/v1/agent/chat/stream", post(chat::chat_stream))
        .route("/api/v1/agent/executions/stop", post(chat::stop_execution))
        .route("/api/v1/agent/coomi/approval", post(chat::resolve_approval))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(CatchPanicLayer::custom(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Storydex Agent service encountered an internal error.",
            )
        }))
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(state.clone(), auth_layer))
        .layer(cors_layer())
        .with_state(state)
}

pub async fn serve(
    listener: TcpListener,
    state: AppState,
    shutdown_timeout: Duration,
) -> anyhow::Result<()> {
    let shutdown = state.shutdown_token();
    axum::serve(listener, router(state.clone()))
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await?;
    anyhow::ensure!(
        state.tasks.wait_for_empty(shutdown_timeout).await,
        "agentd task shutdown exceeded {}ms",
        shutdown_timeout.as_millis()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use serde_json::json;
    use tempfile::tempdir;
    use tower::ServiceExt;

    async fn response_json(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("read response body");
        serde_json::from_slice(&bytes).expect("decode response JSON")
    }

    fn protected_json_request_with_method(
        method: &str,
        uri: &str,
        payload: Value,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&payload).expect("serialize request body"),
            ))
            .expect("request")
    }

    fn protected_json_request(uri: &str, payload: Value) -> Request<Body> {
        protected_json_request_with_method("POST", uri, payload)
    }

    fn protected_get_request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .expect("request")
    }

    #[tokio::test]
    async fn reliability_large_file_full_read_edit_save_and_limit_are_consistent() {
        let root = tempdir().expect("workspace");
        let workspace = root.path().canonicalize().expect("root");
        let original = "正文内容\t\"引用\"\n".repeat(120_000);
        assert!(original.len() > 2 * 1024 * 1024);
        let path = workspace.join("large.md");
        std::fs::write(&path, &original).expect("file");
        let state = AppState::with_paths(
            "test-token",
            root.path().join("home"),
            root.path().join("bridge"),
            Some(workspace),
            None,
        )
        .expect("state");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/file/read",
                json!({"relativePath": "large.md"}),
            ))
            .await
            .expect("read");
        assert_eq!(response.status(), StatusCode::OK);
        let document: Value = serde_json::from_slice(
            &to_bytes(response.into_body(), workspace::FILE_WRITE_BODY_LIMIT)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(document["data"]["content"], original);
        let updated = format!("{original}TAIL_MARKER");
        let saved = router(state.clone()).oneshot(protected_json_request("/api/v1/file/write", json!({
            "relativePath": "large.md", "content": updated, "expectedContentSha256": document["data"]["fullContentSha256"]
        }))).await.expect("save");
        assert_eq!(saved.status(), StatusCode::OK);
        let saved: Value = serde_json::from_slice(
            &to_bytes(saved.into_body(), workspace::FILE_WRITE_BODY_LIMIT)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(std::fs::read_to_string(&path).expect("disk"), updated);
        assert_eq!(saved["data"]["content"], updated);
        // Saving too much must fail before changing the file, including JSON expansion.
        let too_large = router(state)
            .oneshot(protected_json_request(
                "/api/v1/file/write",
                json!({
                    "relativePath": "large.md", "content": "x".repeat(8 * 1024 * 1024 + 1),
                    "expectedContentSha256": saved["data"]["fullContentSha256"]
                }),
            ))
            .await
            .expect("oversize");
        assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response_json(too_large).await["error"]["code"],
            "file_too_large"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("disk"), updated);
    }

    #[tokio::test]
    async fn reliability_file_versions_reject_stale_and_unversioned_writes() {
        let root = tempdir().expect("test fixture");
        let workspace = root.path().canonicalize().expect("test fixture");
        std::fs::write(workspace.join("note.md"), "original").expect("test fixture");
        let state = AppState::with_paths(
            "test-token",
            root.path().join("home"),
            root.path().join("bridge"),
            Some(workspace.clone()),
            None,
        )
        .expect("test fixture");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/file/read",
                json!({"relativePath": "note.md"}),
            ))
            .await
            .expect("test fixture");
        let document = response_json(response).await["data"].clone();
        assert!(
            !document["fullContentSha256"]
                .as_str()
                .expect("test fixture")
                .is_empty()
        );
        let no_version = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/file/write",
                json!({"relativePath": "note.md", "content": "stale"}),
            ))
            .await
            .expect("test fixture");
        assert_eq!(no_version.status(), StatusCode::PRECONDITION_REQUIRED);
        std::fs::write(workspace.join("note.md"), "agent edit").expect("test fixture");
        let stale = router(state.clone()).oneshot(protected_json_request("/api/v1/file/write", json!({"relativePath": "note.md", "content": "stale", "expectedContentSha256": document["fullContentSha256"]}))).await.expect("test fixture");
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let conflict = response_json(stale).await;
        assert_eq!(
            conflict["error"]["details"]["currentDocument"]["content"],
            "agent edit"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("note.md")).expect("test fixture"),
            "agent edit"
        );
        let accepted = router(state).oneshot(protected_json_request("/api/v1/file/write", json!({"relativePath": "note.md", "content": "merged", "expectedContentSha256": conflict["error"]["details"]["currentDocument"]["fullContentSha256"]}))).await.expect("test fixture");
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(workspace.join("note.md")).expect("test fixture"),
            "merged"
        );
    }

    #[tokio::test]
    async fn reliability_wiki_review_routes_round_trip_and_accept_browser_query() {
        let root = tempdir().expect("test fixture");
        let workspace = root.path().canonicalize().expect("test fixture");
        std::fs::create_dir_all(workspace.join(".storydex/characters")).expect("test fixture");
        std::fs::create_dir_all(workspace.join(".storydex/knowledge")).expect("test fixture");
        std::fs::write(workspace.join(".storydex/characters/a.md"), "a knows b")
            .expect("test fixture");
        std::fs::write(workspace.join(".storydex/characters/b.md"), "b").expect("test fixture");
        let service = coomi_services::StorydexKnowledge::new(&workspace).expect("test fixture");
        let initial = service.sync(false).expect("test fixture");
        let nodes = initial["graph"]["nodes"].as_array().expect("test fixture");
        let node = |label| {
            nodes
                .iter()
                .find(|node| node["label"] == label)
                .expect("test fixture")["id"]
                .clone()
        };
        std::fs::write(workspace.join(".storydex/knowledge/relations.json"), serde_json::to_vec(&json!({"relations": [{"id": "r1", "subjectId": node("a"), "objectId": node("b"), "predicate": "knows", "sourceRefs": [{"path": ".storydex/characters/a.md", "quote": "a knows b"}]}]})).expect("test fixture")).expect("test fixture");
        let state = AppState::with_paths(
            "test-token",
            root.path().join("home"),
            root.path().join("bridge"),
            Some(workspace),
            None,
        )
        .expect("test fixture");
        let review = router(state.clone())
            .oneshot(protected_get_request(
                "/api/v1/story/wiki/relations/review?status=review_required&limit=500&offset=0",
            ))
            .await
            .expect("test fixture");
        assert_eq!(review.status(), StatusCode::OK);
        let body = response_json(review).await;
        assert_eq!(body["data"]["total"], 1);
        let expected = body["data"]["relations"][0]["fingerprint"].clone();
        let confirmed = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/story/wiki/relations/r1/confirm",
                json!({"expectedFingerprint": expected}),
            ))
            .await
            .expect("test fixture");
        assert_eq!(confirmed.status(), StatusCode::OK);
        let graph = router(state.clone()).oneshot(protected_get_request("/api/v1/story/wiki/graph?includeReview=true&depth=1&limit=60&offset=0&category=characters")).await.expect("test fixture");
        assert_eq!(graph.status(), StatusCode::OK);
        assert_eq!(
            response_json(graph).await["data"]["graph"]["edges"][0]["reviewStatus"],
            "confirmed"
        );
        let stale = router(state)
            .oneshot(protected_json_request(
                "/api/v1/story/wiki/relations/r1/reject",
                json!({"expectedFingerprint": expected}),
            ))
            .await
            .expect("test fixture");
        assert_eq!(stale.status(), StatusCode::CONFLICT);
    }

    fn encode_query_value(value: &Path) -> String {
        value
            .to_string_lossy()
            .replace('%', "%25")
            .replace(':', "%3A")
            .replace('\\', "%5C")
            .replace('/', "%2F")
            .replace(' ', "%20")
    }

    fn test_contract_path(path: &Path) -> String {
        let value = path.to_string_lossy();
        value
            .strip_prefix("\\\\?\\UNC\\")
            .map(|rest| format!("\\\\{rest}"))
            .or_else(|| value.strip_prefix("\\\\?\\").map(ToOwned::to_owned))
            .unwrap_or_else(|| value.into_owned())
    }

    fn followup_test_state(root: &Path) -> (AppState, PathBuf) {
        let workspace = root.join("workspace");
        let home = root.join("coomi-home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("coomi home");
        let state = AppState::with_paths(
            "test-token",
            home,
            root.join("unused-bridge"),
            Some(root.to_path_buf()),
            None,
        )
        .expect("state");
        (state, workspace)
    }

    fn workspace_test_state(root: &Path) -> (AppState, PathBuf) {
        let workspace = root.join("workspace");
        let home = root.join("coomi-home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("coomi home");
        let state = AppState::with_paths(
            "test-token",
            home,
            root.join("unused-bridge"),
            Some(root.to_path_buf()),
            None,
        )
        .expect("state");
        state
            .select_workspace(workspace.clone())
            .expect("select workspace");
        (state, workspace)
    }

    #[tokio::test]
    async fn health_is_public_and_uses_storydex_envelope() {
        let app = router(AppState::new("test-token").expect("state"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/sys/health")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("health response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["data"]["status"], "ok");
        assert_eq!(body["data"]["service"], API_SERVICE_NAME);
        assert!(
            body["trace"]["traceId"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert_eq!(body["audit"], json!([]));
    }

    #[tokio::test]
    async fn protected_routes_reject_missing_token_with_envelope() {
        let app = router(AppState::new("test-token").expect("state"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/sys/version")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("version response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = response_json(response).await;
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "unauthorized");
    }

    #[tokio::test]
    async fn protected_version_accepts_bearer_token() {
        let app = router(AppState::new("test-token").expect("state"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/sys/version")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("version response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["runtime"], SERVICE_NAME);
        assert_eq!(body["data"]["protocolVersion"], API_PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn protected_version_accepts_desktop_runtime_token() {
        let app = router(AppState::new("test-token").expect("state"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/sys/version")
                    .header("x-storydex-runtime-token", "test-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("version response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["runtime"], SERVICE_NAME);
    }

    #[tokio::test]
    async fn cors_preflight_allows_the_narrow_desktop_runtime_header() {
        let app = router(AppState::new("test-token").expect("state"));
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/v1/sys/version")
                    .header(header::ORIGIN, "http://tauri.localhost")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "x-storydex-runtime-token",
                    )
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("preflight response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&header::HeaderValue::from_static("*"))
        );
        let allowed_methods = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|value| value.to_str().ok())
            .expect("allowed methods");
        assert!(
            allowed_methods
                .split(',')
                .any(|method| method.trim() == "GET")
        );
        let allowed_headers = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|value| value.to_str().ok())
            .expect("allowed headers");
        assert!(
            allowed_headers
                .split(',')
                .any(|name| { name.trim().eq_ignore_ascii_case("x-storydex-runtime-token") })
        );
    }

    #[tokio::test]
    async fn coomi_status_reads_storydex_provider_config_without_exposing_key() {
        let root = tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let config = home.join("config").join("providers.json");
        std::fs::create_dir_all(config.parent().expect("config parent")).expect("config dir");
        std::fs::write(
            &config,
            r#"{
                "version": 1,
                "active": "OPENCODE",
                "providers": {
                    "OPENCODE": {
                        "type": "openai_compatible",
                        "display": "OpenCode",
                        "api_key": "must-not-leak",
                        "base_url": "https://example.invalid/v1",
                        "model": "deepseek-v4-flash"
                    }
                }
            }"#,
        )
        .expect("provider config");
        let state = AppState::with_paths(
            "test-token",
            &home,
            root.path().join("bridge"),
            Some(workspace),
            None,
        )
        .expect("state");
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/agent/coomi/status")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("status response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["providerId"], "OPENCODE");
        assert_eq!(body["data"]["model"], "deepseek-v4-flash");
        assert_eq!(body["data"]["providerType"], "openai_compatible");
        assert_eq!(body["data"]["permissionMode"], "ask_approval");
        assert_eq!(body["data"]["planMode"], false);
        assert_eq!(body["data"]["usedTokens"], 0);
        assert_eq!(body["data"]["reasoningCapability"]["fallbackReason"], "");
        assert_eq!(body["data"]["reasoningRequestPlan"]["fallbackReason"], "");
        assert!(!body.to_string().contains("must-not-leak"));
        assert_eq!(body["audit"][0]["action"], "read_coomi_status");
    }

    #[tokio::test]
    async fn coomi_status_reports_missing_config_without_fallback() {
        let root = tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");
        let state = AppState::with_paths(
            "test-token",
            home,
            root.path().join("bridge"),
            Some(workspace),
            None,
        )
        .expect("state");
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/agent/coomi/status")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("status response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response_json(response).await;
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "provider_config_unavailable");
    }

    #[tokio::test]
    async fn coomi_status_overlays_session_plan_and_context_without_fallback() {
        let root = tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(home.join("config")).expect("provider config directory");
        std::fs::write(
            home.join("config/providers.json"),
            r#"{
                "version": 1,
                "active": "OPENCODE",
                "providers": {
                    "OPENCODE": {
                        "type": "openai_compatible",
                        "display": "OpenCode",
                        "api_key": "secret",
                        "base_url": "https://example.invalid/v1",
                        "model": "deepseek-v4-flash",
                        "context_window": 100000,
                        "auto_compact_token_limit": 80000
                    }
                }
            }"#,
        )
        .expect("provider config");
        let workspace = workspace.canonicalize().expect("canonical workspace");
        let state = AppState::with_paths(
            "test-token",
            &home,
            root.path().join("bridge"),
            Some(workspace.clone()),
            None,
        )
        .expect("state");
        let session_id = "status-session";
        let mut runtime_session =
            coomi_engine::Session::new("OPENCODE", "deepseek-v4-flash", workspace.clone());
        runtime_session.context.estimated_active_tokens = 25_000;
        runtime_session.usage.input_tokens = 1_000;
        runtime_session.usage.output_tokens = 200;
        let runtime_path = home
            .join("sessions")
            .join(format!("{}.json", runtime_session.id));
        std::fs::create_dir_all(runtime_path.parent().expect("session parent")).expect("sessions");
        std::fs::write(
            &runtime_path,
            serde_json::to_vec_pretty(&runtime_session).expect("session bytes"),
        )
        .expect("session");
        let binding_path = chat::session_binding_path(&workspace, session_id);
        std::fs::create_dir_all(binding_path.parent().expect("binding parent"))
            .expect("binding directory");
        std::fs::write(
            binding_path,
            serde_json::to_vec_pretty(&json!({
                "workspaceRoot": test_contract_path(&workspace),
                "storydexSessionId": session_id,
                "runtimeSessionId": runtime_session.id,
                "sessionPath": test_contract_path(&runtime_path),
            }))
            .expect("binding bytes"),
        )
        .expect("binding");
        std::fs::create_dir_all(root.path().join("config")).expect("control config directory");
        std::fs::write(
            root.path().join("config/coomi-runtime.json"),
            serde_json::to_vec_pretty(&json!({
                "permissionMode": "full_access",
                "planModes": {
                    format!("{}::{session_id}", workspace.display()): true
                }
            }))
            .expect("control bytes"),
        )
        .expect("control config");

        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/agent/coomi/status?sessionId={session_id}"
            )))
            .await
            .expect("status response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["permissionMode"], "plan_mode");
        assert_eq!(body["data"]["permissionLabel"], "Plan mode");
        assert_eq!(body["data"]["planMode"], true);
        assert_eq!(body["data"]["contextWindow"], 100000);
        assert_eq!(body["data"]["usedTokens"], 25000);
        assert_eq!(body["data"]["usageRatio"], 0.25);
        assert_eq!(body["data"]["cumulativeTokens"], 1200);
        assert_eq!(body["data"]["compactThreshold"], 80000);
        assert_eq!(body["data"]["warningThreshold"], 60000);

        std::fs::write(&runtime_path, "{").expect("corrupt session");
        let response = router(state)
            .oneshot(protected_get_request(&format!(
                "/api/v1/agent/coomi/status?sessionId={session_id}"
            )))
            .await
            .expect("corrupt status response");
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "session_unavailable"
        );
    }

    #[tokio::test]
    async fn shutdown_endpoint_requests_graceful_stop() {
        let state = AppState::new("test-token").expect("state");
        let shutdown = state.shutdown_token();
        let response = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sys/shutdown")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("shutdown response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(shutdown.is_cancelled());
    }

    #[tokio::test]
    async fn chat_stream_rejects_malformed_json_with_storydex_envelope() {
        let app = router(AppState::new("test-token").expect("state"));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/agent/chat/stream")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{"))
                    .expect("request"),
            )
            .await
            .expect("chat response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response_json(response).await;
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "invalid_request");
    }

    #[tokio::test]
    async fn workspace_routes_require_selection_without_test_boundary() {
        let root = tempdir().expect("root");
        let home = root.path().join("coomi-home");
        std::fs::create_dir_all(&home).expect("home");
        let state =
            AppState::with_paths("test-token", home, root.path().join("bridge"), None, None)
                .expect("state");
        let response = router(state)
            .oneshot(protected_get_request("/api/v1/workspace/project"))
            .await
            .expect("workspace response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "workspace_not_selected"
        );
    }

    #[tokio::test]
    async fn workspace_routes_create_switch_and_mutate_current_project() {
        let root = tempdir().expect("root");
        let boundary = root.path();
        let initial = boundary.join("initial");
        let created = boundary.join("created-project");
        let home = boundary.join("coomi-home");
        std::fs::create_dir_all(&initial).expect("initial");
        std::fs::create_dir_all(&home).expect("home");
        let state = AppState::with_paths(
            "test-token",
            home,
            boundary.join("bridge"),
            Some(boundary.to_path_buf()),
            None,
        )
        .expect("state");

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/project/create",
                json!({"projectPath": created.to_string_lossy(), "architecture": "standard"}),
            ))
            .await
            .expect("create project response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["requiresInitialization"], false);
        assert_eq!(state.current_workspace(), created.canonicalize().ok());

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/file/create",
                json!({"relativePath": "notes/a.md", "content": "hello\nworld"}),
            ))
            .await
            .expect("create file response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["relativePath"],
            "notes/a.md"
        );

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/file/write",
                json!({"relativePath": "notes/a.md", "content": "updated\nworld", "expectedContentSha256": ({ use sha2::Digest; format!("{:x}", sha2::Sha256::digest(b"hello\nworld")) })}),
            ))
            .await
            .expect("write file response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["content"],
            "updated\nworld"
        );

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/search",
                json!({"query": "updated", "limit": 10}),
            ))
            .await
            .expect("search response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert!(body["data"]["items"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["relativePath"] == "notes/a.md")
        }));

        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/workspace/tree"))
            .await
            .expect("tree response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response_json(response).await["data"]["roots"].is_array());

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/project/open",
                json!({"projectPath": initial.to_string_lossy()}),
            ))
            .await
            .expect("open project response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.current_workspace(), initial.canonicalize().ok());

        let outside = tempdir().expect("outside");
        let response = router(state)
            .oneshot(protected_json_request(
                "/api/v1/workspace/project/open",
                json!({"projectPath": outside.path().to_string_lossy()}),
            ))
            .await
            .expect("outside project response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "workspace_outside_refactor_root"
        );
    }

    #[tokio::test]
    async fn workspace_switch_and_project_creation_are_blocked_during_active_execution() {
        let root = tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let other = root.path().join("other");
        let created = root.path().join("created-during-run");
        let home = root.path().join("coomi-home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&other).expect("other workspace");
        std::fs::create_dir_all(&home).expect("coomi home");
        let workspace = workspace.canonicalize().expect("canonical workspace");
        let state = AppState::with_paths(
            "test-token",
            home,
            root.path().join("bridge"),
            Some(root.path().to_path_buf()),
            None,
        )
        .expect("state");
        state
            .select_workspace(workspace.clone())
            .expect("select workspace");
        let (control_sender, _control_receiver) = tokio::sync::mpsc::channel(1);
        let active_guard = state
            .execution_registry()
            .register(
                "active-trace".to_owned(),
                "active-session".to_owned(),
                workspace.clone(),
                execution::ExecutionCancellation::default(),
                control_sender,
            )
            .expect("active execution");

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/project/open",
                json!({"projectPath": other.to_string_lossy()}),
            ))
            .await
            .expect("switch response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response_json(response).await["error"]["code"], "agent_busy");
        assert_eq!(state.current_workspace(), Some(workspace.clone()));

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/project/create",
                json!({"projectPath": created.to_string_lossy(), "architecture": "free"}),
            ))
            .await
            .expect("create response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response_json(response).await["error"]["code"], "agent_busy");
        assert!(!created.exists());

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/project/open",
                json!({"projectPath": workspace.to_string_lossy()}),
            ))
            .await
            .expect("idempotent open response");
        assert_eq!(response.status(), StatusCode::OK);

        drop(active_guard);
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/project/open",
                json!({"projectPath": other.to_string_lossy()}),
            ))
            .await
            .expect("switch after execution response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.current_workspace(), other.canonicalize().ok());
    }

    #[tokio::test]
    async fn help_and_preset_routes_persist_stable_compatible_candidate_state() {
        use base64::Engine;

        let root = tempdir().expect("root");
        let (state, workspace) = workspace_test_state(root.path());
        let nested = workspace.join(".storydex/presets/library/nested");
        std::fs::create_dir_all(&nested).expect("preset directory");
        std::fs::write(
            nested.join("demo.md"),
            "# Demo\n\n## Modules\n- [on] First (advanced)\n- [off] Second (advanced)\n",
        )
        .expect("preset markdown");
        std::fs::write(
            nested.join("demo.preset.json"),
            serde_json::to_vec_pretty(&json!({
                "version": 1,
                "meta": {"name": "Demo", "description": "", "compatible_providers": [], "updated_at": ""},
                "sampling": {"default": {"top_p": 0.8}, "per_purpose": {}},
                "length_contract": {"body_min_chars": 100, "body_target_chars": 200, "body_max_chars": 300, "paragraph_min": 1, "paragraph_max": 3, "required_tags": [], "forbidden_tags": []},
                "thinking": {"enabled": false, "mode": "stage_list", "stages": [], "inject_position": "system_suffix", "visible_in_output": false},
                "style": {"pov": "", "narrator": "", "forbidden_words": [], "forbidden_patterns": [], "style_rules": [], "max_consecutive_repeat": 2},
                "memory": {"summary_format": "scene_outline", "summary_min_chars": 1, "summary_max_chars": 2, "big_summary_trigger_chapters": 3},
                "terms": {"name_alias_map": {}, "term_replace_map": {}, "enforce_at_generation": true},
                "character_voices": {},
                "modules": [
                    {"id": "first", "title": "First", "slot": "advanced", "enabledByDefault": true, "priority": 50, "content": "first rule"},
                    {"id": "second", "title": "Second", "slot": "advanced", "enabledByDefault": false, "priority": 40, "content": "second rule"}
                ]
            }))
            .expect("sidecar JSON"),
        )
        .expect("preset sidecar");

        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/presets/list"))
            .await
            .expect("preset list");
        assert_eq!(response.status(), StatusCode::OK);
        let listed = response_json(response).await;
        assert_eq!(
            listed["data"]["library"][0]["path"],
            ".storydex/presets/library/nested/demo.md"
        );
        assert_eq!(listed["data"]["library"][0]["hasSidecar"], true);

        let preset_path = ".storydex/presets/library/nested/demo.md";
        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/presets/{preset_path}/document"
            )))
            .await
            .expect("preset document");
        assert_eq!(response.status(), StatusCode::OK);
        let document = response_json(response).await;
        assert_eq!(
            document["data"]["document"]["sampling"]["default"]["topP"],
            0.8
        );
        assert_eq!(
            document["data"]["document"]["lengthContract"]["bodyMinChars"],
            100
        );

        let response = router(state.clone())
            .oneshot(protected_json_request(
                &format!("/api/v1/presets/{preset_path}/compile"),
                json!({"presetOverrides": {"temporaryRules": ["turn rule"]}}),
            ))
            .await
            .expect("preset compile");
        assert_eq!(response.status(), StatusCode::OK);
        let compiled = response_json(response).await;
        assert!(
            compiled["data"]["compiledText"]
                .as_str()
                .is_some_and(|text| text.contains("first rule")
                    && text.contains("turn rule")
                    && !text.contains("second rule"))
        );

        let response = router(state.clone())
            .oneshot(protected_json_request_with_method(
                "PATCH",
                &format!("/api/v1/presets/{preset_path}/params"),
                json!({"sampling": {"default": {"topP": 0.65}}}),
            ))
            .await
            .expect("preset patch");
        assert_eq!(response.status(), StatusCode::OK);
        let persisted: Value = serde_json::from_slice(
            &std::fs::read(nested.join("demo.preset.json")).expect("persisted sidecar"),
        )
        .expect("persisted JSON");
        assert_eq!(persisted["sampling"]["default"]["top_p"], 0.65);
        assert!(persisted.get("length_contract").is_some());

        let response = router(state.clone())
            .oneshot(protected_json_request(
                &format!("/api/v1/presets/{preset_path}/activate"),
                json!({}),
            ))
            .await
            .expect("activate preset");
        assert_eq!(response.status(), StatusCode::OK);
        let activated = response_json(response).await;
        assert_eq!(
            activated["data"]["activeMainPreset"],
            ".storydex/presets/active/demo.md"
        );
        assert!(workspace.join(".storydex/presets/active/demo.md").exists());
        assert!(
            workspace
                .join(".storydex/presets/active/demo.preset.json")
                .exists()
        );
        assert!(!nested.join("demo.md").exists());

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/presets/.storydex/presets/active/demo.md/deactivate",
                json!({}),
            ))
            .await
            .expect("deactivate preset");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["activeMainPreset"],
            ""
        );
        assert!(workspace.join(".storydex/presets/library/demo.md").exists());

        let import_body = serde_json::to_vec(&json!({
            "alpha": 1,
            "beta": [1, 2, 3]
        }))
        .expect("import source");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/presets/import/preview",
                json!({"files": [{
                    "name": "opaque.json",
                    "contentBase64": base64::engine::general_purpose::STANDARD.encode(import_body)
                }]}),
            ))
            .await
            .expect("import preview");
        assert_eq!(response.status(), StatusCode::OK);
        let preview = response_json(response).await;
        assert_eq!(preview["data"]["items"][0]["moduleCount"], 1);
        assert_eq!(preview["data"]["items"][0]["relativePath"], "");
        assert!(
            !workspace
                .join(".storydex/presets/library/opaque.md")
                .exists()
        );

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/help/prompts/custom",
                json!({"title": "检查节奏", "promptText": "检查[章节]的节奏。"}),
            ))
            .await
            .expect("create custom prompt");
        assert_eq!(response.status(), StatusCode::OK);
        let created = response_json(response).await;
        let prompt_id = created["data"]["item"]["id"]
            .as_str()
            .expect("custom prompt id");
        assert!(prompt_id.starts_with("custom/"));
        assert_eq!(prompt_id.trim_start_matches("custom/").len(), 32);

        let response = router(state)
            .oneshot(protected_get_request(
                "/api/v1/help/prompts?category=%E8%87%AA%E5%AE%9A%E4%B9%89",
            ))
            .await
            .expect("read custom prompts");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["items"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
    }

    #[tokio::test]
    async fn git_and_wiki_routes_use_selected_workspace_without_query_parameter() {
        let root = tempdir().expect("root");
        let (state, workspace) = workspace_test_state(root.path());
        std::fs::create_dir_all(workspace.join("chapters")).expect("chapters");
        std::fs::write(workspace.join("chapters/001.md"), "fixture story").expect("story");

        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/workspace/git/summary"))
            .await
            .expect("git response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["ok"], true);

        let response = router(state)
            .oneshot(protected_get_request("/api/v1/story/wiki"))
            .await
            .expect("wiki response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["ok"], true);
    }

    #[tokio::test]
    async fn story_settings_requests_never_follow_a_project_switch() {
        let root = tempdir().expect("root");
        let a = root.path().join("A");
        let b = root.path().join("B");
        std::fs::create_dir_all(&a).expect("A");
        std::fs::create_dir_all(&b).expect("B");
        let state = AppState::with_paths(
            "test-token",
            root.path().join("home"),
            root.path().join("bridge"),
            None,
            None,
        )
        .expect("state");
        state.select_workspace(a.clone()).expect("select A");
        let response = router(state.clone())
            .oneshot(protected_json_request_with_method(
                "PUT",
                "/api/v1/workspace/story/settings",
                json!({"workspaceRoot": a, "chapterLengthTier": "long"}),
            ))
            .await
            .expect("settings");
        assert_eq!(response.status(), StatusCode::OK);
        let before =
            std::fs::read(a.join(".storydex/config/project-settings.json")).expect("A settings");
        state.select_workspace(b.clone()).expect("select B");
        for (path, body) in [
            (
                "/api/v1/workspace/story/settings",
                json!({"workspaceRoot": a, "chapterLengthTier": "short"}),
            ),
            (
                "/api/v1/workspace/story/chapters/completion",
                json!({"workspaceRoot": a, "chapterPath": "chapters/第1章", "completed": true}),
            ),
        ] {
            let response = router(state.clone())
                .oneshot(protected_json_request_with_method("PUT", path, body))
                .await
                .expect("stale write");
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(
                response_json(response).await["error"]["code"],
                "workspace_not_selected"
            );
        }
        let query = test_contract_path(&a)
            .replace('\\', "/")
            .replace(':', "%3A")
            .replace(' ', "%20");
        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/workspace/story/settings?workspaceRoot={query}"
            )))
            .await
            .expect("stale read");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            std::fs::read(a.join(".storydex/config/project-settings.json")).expect("unchanged A"),
            before
        );
        assert!(!b.join(".storydex/config/project-settings.json").exists());
        assert!(!b.join(".storydex/memory/chapter-progress.json").exists());
    }

    #[tokio::test]
    async fn story_chapters_sort_flat_manuscripts_and_share_completion_contract() {
        let root = tempdir().expect("root");
        let (state, workspace) = workspace_test_state(root.path());
        std::fs::create_dir_all(workspace.join("chapters/第十章 归来")).expect("chapter directory");
        for name in [
            "README.md",
            "readme.txt",
            "目录.md",
            "章纲.md",
            "第三章-二次定影.md",
            "第一章-显影.md",
            "第二章-渡口.txt",
            "尾声.md",
            "第十章 归来/正文.md",
        ] {
            std::fs::write(workspace.join("chapters").join(name), "正文保持不变").expect("fixture");
        }
        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/story/chapters"))
            .await
            .expect("list");
        assert_eq!(response.status(), StatusCode::OK);
        let payload = response_json(response).await;
        let chapters = payload["data"]["items"].as_array().expect("chapters");
        assert_eq!(
            chapters
                .iter()
                .map(|chapter| chapter["displayName"].as_str().expect("test fixture"))
                .collect::<Vec<_>>(),
            [
                "第一章-显影",
                "第二章-渡口",
                "第三章-二次定影",
                "第十章 归来",
                "尾声"
            ]
        );
        assert_eq!(
            chapters
                .iter()
                .map(|chapter| chapter["chapterNumber"].as_u64().expect("test fixture"))
                .collect::<Vec<_>>(),
            [1, 2, 3, 10, 11]
        );
        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/workspace/tree"))
            .await
            .expect("tree");
        let tree = response_json(response).await;
        let chapter_tree = tree["data"]["roots"]
            .as_array()
            .expect("test fixture")
            .iter()
            .find(|node| node["relativePath"] == "chapters")
            .expect("test fixture");
        let indexed = chapter_tree["children"]
            .as_array()
            .expect("test fixture")
            .iter()
            .filter(|node| node["isChapter"] == true)
            .collect::<Vec<_>>();
        assert_eq!(
            indexed
                .iter()
                .map(|node| node["relativePath"].clone())
                .collect::<Vec<_>>(),
            chapters
                .iter()
                .map(|chapter| chapter["relativePath"].clone())
                .collect::<Vec<_>>()
        );
        for chapter_path in [
            "chapters/第一章-显影.md",
            "chapters/第二章-渡口.txt",
            "chapters/第十章 归来",
        ] {
            for completed in [true, false] {
                let response = router(state.clone()).oneshot(protected_json_request_with_method("PUT",
                    "/api/v1/workspace/story/chapters/completion",
                    json!({"workspaceRoot": workspace, "chapterPath": chapter_path, "completed": completed}))).await.expect("completion update");
                assert_eq!(response.status(), StatusCode::OK);
                let response = router(state.clone())
                    .oneshot(protected_get_request("/api/v1/story/chapters"))
                    .await
                    .expect("list after update");
                let payload = response_json(response).await;
                let chapter = payload["data"]["items"]
                    .as_array()
                    .expect("test fixture")
                    .iter()
                    .find(|chapter| chapter["relativePath"] == chapter_path)
                    .expect("test fixture");
                assert_eq!(chapter["completed"], completed);
            }
        }
        for chapter_path in [
            "chapters/README.md",
            "chapters/章纲.md",
            "chapters/第十章 归来/正文.md",
        ] {
            let response = router(state.clone()).oneshot(protected_json_request_with_method("PUT",
                "/api/v1/workspace/story/chapters/completion",
                json!({"workspaceRoot": workspace, "chapterPath": chapter_path, "completed": true}))).await.expect("non-chapter update");
            assert!(response.status().is_client_error());
            assert_eq!(
                response_json(response).await["error"]["code"],
                "chapter_path_invalid"
            );
        }
        assert_eq!(
            std::fs::read_to_string(workspace.join("chapters/第一章-显影.md"))
                .expect("test fixture"),
            "正文保持不变"
        );
    }

    #[tokio::test]
    async fn story_and_system_routes_persist_candidate_state() {
        let root = tempdir().expect("root");
        let (state, workspace) = workspace_test_state(root.path());
        std::fs::create_dir_all(workspace.join("chapters/第1章")).expect("chapter");
        std::fs::create_dir_all(workspace.join(".storydex/memory/current-state"))
            .expect("current state");
        std::fs::create_dir_all(workspace.join(".storydex/memory/chapters/第1章"))
            .expect("snapshots");
        std::fs::write(
            workspace.join(".storydex/memory/current-state/全部变量.json"),
            r#"{"fullState":{"location":"fixture"}}"#,
        )
        .expect("current state file");
        std::fs::write(
            workspace.join(".storydex/memory/chapters/第1章/001.variables.json"),
            r#"{"segment":"001"}"#,
        )
        .expect("snapshot");
        std::fs::write(
            workspace.join(".storydex/memory/current-state/最新快照索引.json"),
            r#"{"latestSnapshotPath":".storydex/memory/chapters/第1章/001.variables.json"}"#,
        )
        .expect("latest snapshot index");

        let response = router(state.clone())
            .oneshot(protected_json_request_with_method(
                "PUT",
                "/api/v1/workspace/story/settings",
                json!({
                    "segmentExtension": ".txt",
                    "maxSegmentsPerChapter": 4,
                    "storyFragmentCount": 2,
                    "chapterLengthTier": "long",
                    "chapterWordCountTarget": 6000,
                    "storyFragmentWordCountMin": 3000,
                    "storyFragmentWordCountMax": 4800,
                    "preciseWordCountEnabled": true,
                    "continuityTrackingEnabled": false,
                    "storyCraftEnabled": false,
                    "autoUpdateVariables": true,
                    "autoUpdateWiki": true,
                    "agentCommitPromptEnabled": false,
                    "autoNameChapterTitle": true,
                    "contextConcisionMinCalls": 1,
                    "contextConcisionMaxCalls": 3,
                    "contextConcisionMaxInputTokens": 16000,
                    "chapterCompletion": {}
                }),
            ))
            .await
            .expect("story settings response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["segmentExtension"], ".txt");
        assert_eq!(body["data"]["chapterLengthTier"], "long");
        assert_eq!(body["data"]["storyLengthTierEnabled"], true);
        assert!(body["data"]["chapterWordCountTarget"].is_null());
        assert!(body["data"]["storyFragmentWordCountMin"].is_null());
        assert!(body["data"]["storyFragmentWordCountMax"].is_null());
        assert!(body["data"]["preciseWordCountEnabled"].is_null());
        assert_eq!(body["data"]["continuityTrackingEnabled"], false);
        assert_eq!(body["data"]["storyCraftEnabled"], false);

        let response = router(state.clone())
            .oneshot(protected_json_request_with_method(
                "PUT",
                "/api/v1/workspace/story/chapters/completion",
                json!({"chapterPath": "chapters/第1章", "completed": true}),
            ))
            .await
            .expect("completion response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["chapterCompletion"]["chapters/第1章"], true);
        assert_eq!(body["data"]["storyCraftEnabled"], false);
        assert_eq!(body["data"]["segmentExtension"], ".txt");
        assert!(body["data"]["chapterWordCountTarget"].is_null());
        assert!(body["data"]["preciseWordCountEnabled"].is_null());

        // Older clients may still send the removed flag, which no longer persists.
        let response = router(state.clone())
            .oneshot(protected_json_request_with_method(
                "PUT",
                "/api/v1/workspace/story/settings",
                json!({"preciseWordCountEnabled": false}),
            ))
            .await
            .expect("disable strict checking");
        assert_eq!(response.status(), StatusCode::OK);
        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/workspace/story/settings"))
            .await
            .expect("reload settings");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["chapterLengthTier"], "long");
        assert!(body["data"]["chapterWordCountTarget"].is_null());
        assert!(body["data"]["preciseWordCountEnabled"].is_null());
        assert_eq!(body["data"]["continuityTrackingEnabled"], false);
        assert_eq!(body["data"]["storyCraftEnabled"], false);

        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/story/chapters"))
            .await
            .expect("chapters response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["items"][0]["completed"],
            true
        );

        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/story/current-state"))
            .await
            .expect("current state response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["data"]["fullState"]["location"],
            "fixture"
        );

        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/story/snapshots/latest"))
            .await
            .expect("latest snapshot response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["snapshot"]["segment"],
            "001"
        );

        std::fs::write(
            workspace.join(".storydex/memory/current-state/最新快照索引.json"),
            r#"{"latestSnapshotPath":"../outside.json"}"#,
        )
        .expect("invalid latest snapshot index");
        let response = router(state.clone())
            .oneshot(protected_get_request("/api/v1/story/snapshots/latest"))
            .await
            .expect("invalid latest snapshot response");
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "snapshot_path_invalid"
        );

        let response = router(state.clone())
            .oneshot(protected_get_request(
                "/api/v1/workspace/story/templates/chapters",
            ))
            .await
            .expect("chapter templates response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response_json(response).await["data"]["items"][0]["relativePath"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );

        let response = router(state.clone())
            .oneshot(protected_json_request_with_method(
                "PUT",
                "/api/v1/sys/ui-preferences",
                json!({
                    "theme": "dark",
                    "activeActivity": "resources",
                    "workbenchMode": "storydex",
                    "sidebarWidth": 9999,
                    "sidebarCollapsed": false,
                    "agentCollapsed": false,
                    "agentWidth": 1,
                    "leftPaneFontScale": 100,
                    "centerPaneFontScale": 110,
                    "rightPaneFontScale": 100,
                    "fontFamily": "system"
                }),
            ))
            .await
            .expect("UI preferences response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["sidebarWidth"], 520);
        assert_eq!(body["data"]["agentWidth"], 320);

        let response = router(state.clone())
            .oneshot(protected_json_request_with_method(
                "PUT",
                "/api/v1/sys/agent-settings",
                json!({"coomiMemoryEnabled": false, "wikiContextEnabled": true}),
            ))
            .await
            .expect("Agent settings response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["coomiMemoryEnabled"],
            false
        );

        let response = router(state)
            .oneshot(protected_get_request("/api/v1/sys/bootstrap"))
            .await
            .expect("bootstrap response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["uiPreferences"]["theme"], "dark");
        assert!(body["data"]["globalRoot"].as_str().is_some());
    }

    #[tokio::test]
    async fn followup_routes_enforce_idempotency_stale_trace_and_corruption() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let workspace_root = workspace.to_string_lossy().into_owned();
        let payload = json!({
            "messageId": "followup-1",
            "sessionId": "session-1",
            "workspaceRoot": workspace_root,
            "content": "continue from the durable queue",
            "mode": "queued"
        });

        for _ in 0..2 {
            let response = router(state.clone())
                .oneshot(protected_json_request(
                    "/api/v1/agent/followups",
                    payload.clone(),
                ))
                .await
                .expect("enqueue response");
            assert_eq!(response.status(), StatusCode::OK);
            let body = response_json(response).await;
            assert_eq!(body["data"]["message"]["status"], "pending");
        }

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/agent/followups",
                json!({
                    "messageId": "followup-1",
                    "sessionId": "session-1",
                    "workspaceRoot": workspace.to_string_lossy(),
                    "content": "conflicting content",
                    "mode": "queued"
                }),
            ))
            .await
            .expect("conflict response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "message_id_conflict"
        );

        state
            .followup_store()
            .set_active(&workspace, "session-2", "trace-current")
            .expect("set active trace");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/agent/followups",
                json!({
                    "messageId": "steer-stale",
                    "sessionId": "session-2",
                    "workspaceRoot": workspace.to_string_lossy(),
                    "expectedTraceId": "trace-old",
                    "content": "steer this turn",
                    "mode": "steer"
                }),
            ))
            .await
            .expect("stale trace response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "stale_trace"
        );

        let mailbox_root = workspace.join(".storydex").join(".agent").join("followups");
        let mailbox_path = std::fs::read_dir(&mailbox_root)
            .expect("mailbox directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                std::fs::read_to_string(path).is_ok_and(|value| value.contains("followup-1"))
            })
            .expect("session-1 mailbox path");
        std::fs::write(mailbox_path, b"not-json").expect("corrupt mailbox");
        let response = router(state)
            .oneshot(protected_json_request(
                "/api/v1/agent/followups",
                json!({
                    "messageId": "followup-2",
                    "sessionId": "session-1",
                    "workspaceRoot": workspace.to_string_lossy(),
                    "content": "must fail closed",
                    "mode": "queued"
                }),
            ))
            .await
            .expect("corrupt mailbox response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "corrupt_followup_mailbox"
        );
    }

    #[tokio::test]
    async fn followup_routes_accept_unicode_workspace_paths_without_panic() {
        let root = tempdir().expect("root");
        let (state, _) = followup_test_state(root.path());
        let workspace = root.path().join("中文工作区");
        std::fs::create_dir_all(&workspace).expect("unicode workspace");
        let encoded_workspace = encode_query_value(&workspace);

        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/agent/followups?sessionId=unicode-session&workspaceRoot={encoded_workspace}"
            )))
            .await
            .expect("unicode followup list response");
        assert_eq!(response.status(), StatusCode::OK);

        let response = router(state)
            .oneshot(protected_json_request(
                "/api/v1/agent/followups",
                json!({
                    "messageId": "unicode-followup",
                    "sessionId": "unicode-session",
                    "workspaceRoot": workspace.to_string_lossy(),
                    "content": "中文路径回归测试",
                    "mode": "queued"
                }),
            ))
            .await
            .expect("unicode followup enqueue response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["message"]["status"],
            "pending"
        );
    }

    #[tokio::test]
    async fn followup_patch_and_delete_routes_are_idempotent() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let workspace_root = workspace.to_string_lossy().into_owned();
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/agent/followups",
                json!({
                    "messageId": "followup-mutation-1",
                    "sessionId": "session-mutation",
                    "workspaceRoot": workspace_root,
                    "content": "first content",
                    "mode": "queued"
                }),
            ))
            .await
            .expect("enqueue response");
        assert_eq!(response.status(), StatusCode::OK);

        let patch_payload = json!({
            "sessionId": "session-mutation",
            "workspaceRoot": workspace.to_string_lossy(),
            "content": "updated content"
        });
        for _ in 0..2 {
            let response = router(state.clone())
                .oneshot(protected_json_request_with_method(
                    "PATCH",
                    "/api/v1/agent/followups/followup-mutation-1",
                    patch_payload.clone(),
                ))
                .await
                .expect("patch response");
            assert_eq!(response.status(), StatusCode::OK);
            let body = response_json(response).await;
            assert_eq!(body["data"]["message"]["content"], "updated content");
            assert_eq!(body["data"]["message"]["status"], "pending");
        }

        let encoded_workspace = workspace
            .to_string_lossy()
            .replace('%', "%25")
            .replace(':', "%3A")
            .replace('\\', "%5C")
            .replace('/', "%2F");
        let delete_uri = format!(
            "/api/v1/agent/followups/followup-mutation-1?sessionId=session-mutation&workspaceRoot={encoded_workspace}"
        );
        for _ in 0..2 {
            let response = router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(&delete_uri)
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .body(Body::empty())
                        .expect("delete request"),
                )
                .await
                .expect("delete response");
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response_json(response).await["data"]["message"]["status"],
                "cancelled"
            );
        }

        let mailbox = state
            .followup_store()
            .list(&workspace, "session-mutation")
            .expect("mailbox");
        assert_eq!(mailbox.revision, 3);
        assert_eq!(mailbox.messages.len(), 1);
        assert_eq!(mailbox.messages[0].content, "updated content");
        assert_eq!(mailbox.messages[0].status, "cancelled");
        assert_eq!(
            mailbox
                .events
                .iter()
                .filter(|event| event["_type"] == "FollowupUpdated")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn followup_route_rejects_workspace_outside_refactor_root() {
        let root = tempdir().expect("root");
        let outside = tempdir().expect("outside");
        let (state, _) = followup_test_state(root.path());
        let response = router(state)
            .oneshot(protected_json_request(
                "/api/v1/agent/followups",
                json!({
                    "messageId": "outside-1",
                    "sessionId": "session-1",
                    "workspaceRoot": outside.path().to_string_lossy(),
                    "content": "must stay inside fixture root",
                    "mode": "queued"
                }),
            ))
            .await
            .expect("outside workspace response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "workspace_outside_refactor_root"
        );
    }

    #[tokio::test]
    async fn rust_project_routes_write_projection_and_finish_local_git() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let encoded = encode_query_value(&workspace);

        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/v1/workspace/git/init?workspaceRoot={encoded}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("git init request"),
            )
            .await
            .expect("git init response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["data"]["initialized"], true);

        let projection = json!({
            "workspaceRoot": workspace.to_string_lossy(),
            "payload": {
                "schemaVersion": 3,
                "entries": [{"id": "character:lin", "title": "林澈"}],
                "graph": {"nodes": [{"id": "character:lin", "label": "林澈"}], "edges": []}
            },
            "markdown": "# WIKI\n\n- 林澈\n",
            "index": {"schemaVersion": 3, "entries": [{"id": "character:lin"}]},
            "status": {"schemaVersion": 3, "status": "ready", "knowledgeRevision": 1},
            "sourceSnapshot": {"sources": []}
        });
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/story/wiki/projection",
                projection,
            ))
            .await
            .expect("projection response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["event"], "KnowledgeProjectionUpdated");
        assert_eq!(
            body["data"]["changedPaths"].as_array().map(Vec::len),
            Some(5)
        );
        assert!(
            body["data"]["graphChecksum"]
                .as_str()
                .is_some_and(|value| value.starts_with("sha256:"))
        );

        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/story/wiki?workspaceRoot={encoded}"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("wiki read request"),
            )
            .await
            .expect("wiki read response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["wiki"]["entries"][0]["title"],
            "林澈"
        );

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/commit",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "message": "故事：提交 Rust WIKI 投影"
                }),
            ))
            .await
            .expect("git commit response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["created"], true);
        assert_eq!(body["data"]["event"], "GitAutoCommit");
        assert_eq!(body["data"]["summary"]["clean"], true);

        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/workspace/git/summary?workspaceRoot={encoded}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("git summary request"),
            )
            .await
            .expect("git summary response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["data"]["clean"], true);
    }

    #[tokio::test]
    async fn rust_wiki_sync_exposes_cold_incremental_noop_and_graph_contract() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let chapters = workspace.join("chapters");
        std::fs::create_dir_all(&chapters).expect("chapters");
        std::fs::write(chapters.join("001.md"), "# 第一章\n林澈抵达雾港。\n").expect("chapter");
        let payload = json!({"workspaceRoot": workspace.to_string_lossy()});

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/story/wiki/sync",
                payload.clone(),
            ))
            .await
            .expect("cold sync response");
        assert_eq!(response.status(), StatusCode::OK);
        let cold = response_json(response).await;
        assert_eq!(cold["data"]["knowledgeRevision"], 1);
        assert_eq!(cold["data"]["event"]["type"], "KnowledgeProjectionUpdated");

        let encoded = encode_query_value(&workspace);
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/story/wiki/sync?workspaceRoot={encoded}"))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("query-only sync request"),
            )
            .await
            .expect("noop sync response");
        assert_eq!(response.status(), StatusCode::OK);
        let noop = response_json(response).await;
        assert_eq!(noop["data"]["noChanges"], true);
        assert_eq!(noop["data"]["knowledgeRevision"], 1);

        std::fs::write(chapters.join("001.md"), "# 第一章\n林澈离开雾港。\n")
            .expect("chapter edit");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/story/wiki/sync",
                payload.clone(),
            ))
            .await
            .expect("incremental sync response");
        let incremental = response_json(response).await;
        assert_eq!(incremental["data"]["knowledgeRevision"], 2);
        assert_eq!(
            incremental["data"]["changeSet"]["modifiedSourcePaths"],
            json!(["chapters/001.md"])
        );

        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/story/wiki/graph?workspaceRoot={encoded}&q=%E6%9E%97%E6%BE%88"
            )))
            .await
            .expect("graph response");
        assert_eq!(response.status(), StatusCode::OK);
        let graph = response_json(response).await;
        assert_eq!(graph["data"]["mode"], "search");
        assert_eq!(graph["data"]["knowledgeRevision"], 2);
        assert_eq!(graph["data"]["returnedNodeCount"], 1);
        assert_eq!(graph["data"]["hasMore"], false);
        assert_eq!(graph["data"]["pagination"]["nextOffset"], Value::Null);
        assert!(
            graph["data"]["graph"]["nodes"]
                .as_array()
                .is_some_and(|nodes| !nodes.is_empty())
        );

        let response = router(state)
            .oneshot(protected_get_request(&format!(
                "/api/v1/story/wiki/graph?workspaceRoot={encoded}&q=not-present"
            )))
            .await
            .expect("empty graph response");
        let empty = response_json(response).await;
        assert_eq!(empty["data"]["entries"], json!([]));
        assert_eq!(empty["data"]["graph"]["nodes"], json!([]));
        assert_eq!(empty["data"]["matchedEntryIds"], json!([]));
    }

    #[tokio::test]
    async fn rust_wiki_all_view_includes_cross_category_relations_with_named_endpoints() {
        let root = tempdir().expect("root");
        let (state, workspace) = workspace_test_state(root.path());
        for directory in [
            ".storydex/characters",
            ".storydex/worldbook",
            ".storydex/knowledge",
        ] {
            std::fs::create_dir_all(workspace.join(directory)).expect("test fixture");
        }
        std::fs::write(
            workspace.join(".storydex/characters/沈砚秋.md"),
            "母亲柳素贞",
        )
        .expect("test fixture");
        std::fs::write(
            workspace.join(".storydex/worldbook/时间线.md"),
            "沈砚秋生于1908年",
        )
        .expect("test fixture");
        let service = coomi_services::StorydexKnowledge::new(&workspace).expect("test fixture");
        let initial = service.sync(false).expect("test fixture");
        let node_id = |label| {
            initial["graph"]["nodes"]
                .as_array()
                .expect("test fixture")
                .iter()
                .find(|node| node["label"] == label)
                .expect("test fixture")["id"]
                .clone()
        };
        std::fs::write(workspace.join(".storydex/knowledge/relations.json"), serde_json::to_vec(&json!({"relations": [{
            "id": "birth", "subjectId": node_id("沈砚秋"), "objectId": node_id("时间线"), "predicate": "生于1908年",
            "sourceRefs": [{"path": ".storydex/worldbook/时间线.md", "quote": "沈砚秋生于1908年"}]
        }]})).expect("test fixture")).expect("test fixture");
        let pending = service.sync(false).expect("test fixture");
        assert_eq!(pending["relations"][0]["subject"], "沈砚秋");
        assert_eq!(pending["relations"][0]["object"], "时间线");
        service
            .review_relation(
                "birth",
                pending["relations"][0]["fingerprint"]
                    .as_str()
                    .expect("test fixture"),
                "confirmed",
                &json!({}),
            )
            .expect("test fixture");
        for (category, nodes, edges) in [("characters", 1, 0), ("setting", 1, 0), ("all", 2, 1)] {
            let response = router(state.clone())
                .oneshot(protected_get_request(&format!(
                    "/api/v1/story/wiki/graph?category={category}"
                )))
                .await
                .expect("test fixture");
            assert_eq!(response.status(), StatusCode::OK);
            let graph = response_json(response).await;
            assert_eq!(graph["data"]["total"]["nodeCount"], nodes, "{category}");
            assert_eq!(
                graph["data"]["total"]["confirmedEdgeCount"], edges,
                "{category}"
            );
            assert_eq!(
                graph["data"]["graph"]["edges"]
                    .as_array()
                    .expect("test fixture")
                    .len(),
                edges as usize
            );
        }
    }

    #[tokio::test]
    async fn wiki_snapshot_only_routes_read_saved_data_without_building_a_projection() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let encoded = encode_query_value(&workspace);
        let cases = [
            ("", "/data/knowledgeRevision", json!(7)),
            ("/graph", "/data/knowledgeRevision", json!(7)),
            ("/relations/review", "/data/relations/0/id", json!("r1")),
        ];
        for (suffix, _, _) in &cases {
            let uri =
                format!("/api/v1/story/wiki{suffix}?workspaceRoot={encoded}&snapshotOnly=true");
            let response = router(state.clone())
                .oneshot(protected_get_request(&uri))
                .await
                .expect("cold snapshot response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(
                response_json(response).await["error"]["code"],
                "wiki_projection_missing"
            );
        }
        assert!(!workspace.join(".storydex").exists());
        let wiki = workspace.join(".storydex/wiki");
        std::fs::create_dir_all(&wiki).expect("wiki");
        let graph = json!({
            "knowledgeRevision": 7, "entries": [], "graph": {"nodes": [], "edges": []},
            "relations": [{"id": "r1", "reviewStatus": "review_required"}]
        });
        std::fs::write(wiki.join("knowledge_graph.json"), graph.to_string()).expect("snapshot");
        for (suffix, pointer, expected) in cases {
            let uri =
                format!("/api/v1/story/wiki{suffix}?workspaceRoot={encoded}&snapshotOnly=true");
            let response = router(state.clone())
                .oneshot(protected_get_request(&uri))
                .await
                .expect("warm snapshot response");
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response_json(response).await.pointer(pointer),
                Some(&expected)
            );
        }
        assert!(!workspace.join(".storydex/.agent").exists());
        assert!(!workspace.join(".storydex/knowledge").exists());
    }

    #[tokio::test]
    async fn rust_wiki_graph_paginates_without_rewriting_the_warm_projection() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let chapters = workspace.join("chapters");
        std::fs::create_dir_all(&chapters).expect("chapters");
        for index in 1..=3 {
            std::fs::write(
                chapters.join(format!("{index:03}.md")),
                format!("# 第{index}章\n第{index}段正文。\n"),
            )
            .expect("chapter");
        }
        let payload = json!({"workspaceRoot": workspace.to_string_lossy()});
        let response = router(state.clone())
            .oneshot(protected_json_request("/api/v1/story/wiki/sync", payload))
            .await
            .expect("sync response");
        assert_eq!(response.status(), StatusCode::OK);

        let graph_path = workspace.join(".storydex/wiki/knowledge_graph.json");
        let before_bytes = std::fs::read(&graph_path).expect("graph bytes");
        let before_modified = std::fs::metadata(&graph_path)
            .expect("graph metadata")
            .modified()
            .expect("graph modified time");
        let encoded = encode_query_value(&workspace);
        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/story/wiki/graph?workspaceRoot={encoded}&category=plot&limit=1&offset=0"
            )))
            .await
            .expect("first graph page");
        let first = response_json(response).await;
        assert_eq!(first["data"]["mode"], "category");
        assert_eq!(first["data"]["returnedNodeCount"], 1);
        assert_eq!(first["data"]["hasMore"], true);
        assert_eq!(first["data"]["nextOffset"], 1);
        assert_eq!(first["data"]["pagination"]["limit"], 1);

        let response = router(state)
            .oneshot(protected_get_request(&format!(
                "/api/v1/story/wiki/graph?workspaceRoot={encoded}&category=plot&limit=1&offset=1"
            )))
            .await
            .expect("second graph page");
        let second = response_json(response).await;
        assert_eq!(second["data"]["returnedNodeCount"], 1);
        assert_eq!(second["data"]["nextOffset"], 2);
        assert_ne!(
            first["data"]["graph"]["nodes"][0]["id"],
            second["data"]["graph"]["nodes"][0]["id"]
        );
        assert_eq!(
            std::fs::read(&graph_path).expect("warm graph bytes"),
            before_bytes
        );
        assert_eq!(
            std::fs::metadata(&graph_path)
                .expect("warm graph metadata")
                .modified()
                .expect("warm graph modified time"),
            before_modified
        );
    }

    #[tokio::test]
    async fn rust_wiki_routes_expose_last_good_status_and_recover_after_write_failure() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let chapters = workspace.join("chapters");
        std::fs::create_dir_all(&chapters).expect("chapters");
        let chapter = chapters.join("001.md");
        std::fs::write(&chapter, "# 第一章\nlast-good 正文。\n").expect("chapter");
        let payload = json!({"workspaceRoot": workspace.to_string_lossy()});
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/story/wiki/sync",
                payload.clone(),
            ))
            .await
            .expect("baseline sync");
        assert_eq!(response.status(), StatusCode::OK);
        let graph_path = workspace.join(".storydex/wiki/knowledge_graph.json");
        let baseline_graph = std::fs::read(&graph_path).expect("baseline graph");

        let blocked = workspace.join(".storydex/wiki/WIKI.md");
        std::fs::remove_file(&blocked).expect("remove markdown");
        std::fs::create_dir(&blocked).expect("block markdown target");
        std::fs::write(&chapter, "# 第一章\nfailed-write 正文。\n").expect("chapter edit");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/story/wiki/sync",
                payload.clone(),
            ))
            .await
            .expect("failed sync response");
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            std::fs::read(&graph_path).expect("last-good graph"),
            baseline_graph
        );

        let encoded = encode_query_value(&workspace);
        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/story/wiki?workspaceRoot={encoded}"
            )))
            .await
            .expect("last-good read");
        let wiki = response_json(response).await;
        assert_eq!(wiki["data"]["status"], "error");
        assert_eq!(wiki["data"]["projectionFreshness"], "stale");
        assert_eq!(wiki["data"]["lastSuccessfulRevision"], 1);
        assert_eq!(wiki["data"]["wiki"]["status"], "error");

        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/story/wiki/graph?workspaceRoot={encoded}&category=plot"
            )))
            .await
            .expect("unavailable graph read");
        let graph = response_json(response).await;
        assert_eq!(graph["data"]["mode"], "unavailable");
        assert_eq!(graph["data"]["status"], "error");
        assert_eq!(graph["data"]["graph"]["nodes"], json!([]));

        std::fs::remove_dir(&blocked).expect("unblock markdown target");
        let response = router(state)
            .oneshot(protected_json_request("/api/v1/story/wiki/sync", payload))
            .await
            .expect("recovery sync");
        assert_eq!(response.status(), StatusCode::OK);
        let recovered = response_json(response).await;
        assert_eq!(recovered["data"]["status"], "ready");
        assert_eq!(recovered["data"]["knowledgeRevision"], 2);
        assert_eq!(recovered["data"]["lastSuccessfulRevision"], 2);
    }

    #[tokio::test]
    async fn rust_git_restore_route_matches_stable_observable_fields() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let encoded = encode_query_value(&workspace);
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/v1/workspace/git/init?workspaceRoot={encoded}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("git init request"),
            )
            .await
            .expect("git init response");
        assert_eq!(response.status(), StatusCode::OK);

        std::fs::write(workspace.join("story.md"), "第一版\n").expect("first story");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/commit",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "message": "故事：第一版"
                }),
            ))
            .await
            .expect("first commit response");
        assert_eq!(response.status(), StatusCode::OK);
        let first = response_json(response).await;
        let first_id = first["data"]["commit"]["id"]
            .as_str()
            .expect("first commit id")
            .to_owned();

        std::fs::write(workspace.join("story.md"), "第二版\n").expect("second story");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/commit",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "message": "故事：第二版"
                }),
            ))
            .await
            .expect("second commit response");
        assert_eq!(response.status(), StatusCode::OK);

        std::fs::write(workspace.join("story.md"), "待备份草稿\n").expect("dirty story");
        std::fs::write(workspace.join("scratch.tmp"), "temporary\n").expect("scratch");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/restore",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "commitId": first_id,
                    "createBackup": true
                }),
            ))
            .await
            .expect("restore response");
        assert_eq!(response.status(), StatusCode::OK);
        let restored = response_json(response).await;
        assert_eq!(restored["data"]["restored"], true);
        assert_eq!(restored["data"]["restoredCommit"]["id"], first_id);
        assert_eq!(restored["data"]["summary"]["head"]["id"], first_id);
        assert!(
            restored["data"]["backupCommit"]["subject"]
                .as_str()
                .is_some_and(|subject| subject.starts_with("workspace: backup before restore to "))
        );
        assert!(
            restored["data"]["backupRef"]
                .as_str()
                .is_some_and(|value| value.starts_with("storydex-backup-"))
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("story.md"))
                .expect("restored story")
                .replace("\r\n", "\n"),
            "第一版\n"
        );
        assert!(!workspace.join("scratch.tmp").exists());

        let response = router(state)
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/restore",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "commitId": first_id,
                    "createBackup": false
                }),
            ))
            .await
            .expect("no-op restore response");
        assert_eq!(response.status(), StatusCode::OK);
        let no_op = response_json(response).await;
        assert_eq!(no_op["data"]["restored"], false);
        assert_eq!(no_op["data"]["restoredCommit"]["id"], first_id);
        assert!(no_op["data"]["backupCommit"].is_null());
        assert_eq!(no_op["data"]["backupRef"], "");
    }

    #[tokio::test]
    async fn rust_project_routes_cover_git_diff_timeline_and_worldlines() {
        let root = tempdir().expect("root");
        let (state, workspace) = followup_test_state(root.path());
        let encoded = encode_query_value(&workspace);

        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/v1/workspace/git/init?workspaceRoot={encoded}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("git init request"),
            )
            .await
            .expect("git init response");
        assert_eq!(response.status(), StatusCode::OK);

        std::fs::write(workspace.join("story.md"), "共同前史\n").expect("baseline story");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/commit",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "message": "故事：共同前史"
                }),
            ))
            .await
            .expect("baseline commit response");
        assert_eq!(response.status(), StatusCode::OK);
        let baseline = response_json(response).await;
        let baseline_id = baseline["data"]["commit"]["id"]
            .as_str()
            .expect("baseline commit id")
            .to_owned();

        std::fs::write(workspace.join("story.md"), "改写主线\n").expect("changed story");
        std::fs::write(workspace.join("新章.md"), "新内容\n").expect("unicode story");
        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/workspace/git/diff?workspaceRoot={encoded}"
            )))
            .await
            .expect("diff response");
        assert_eq!(response.status(), StatusCode::OK);
        let diff = response_json(response).await;
        assert_eq!(diff["data"]["totals"]["files"], 2);
        assert!(diff["data"]["files"].as_array().is_some_and(|files| {
            files
                .iter()
                .any(|file| file["relativePath"] == "新章.md" && file["added"] == 1)
        }));

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/commit",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "message": "故事：改写主线"
                }),
            ))
            .await
            .expect("second commit response");
        assert_eq!(response.status(), StatusCode::OK);
        let second = response_json(response).await;
        let second_id = second["data"]["commit"]["id"]
            .as_str()
            .expect("second commit id")
            .to_owned();

        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/workspace/git/commit-diff?workspaceRoot={encoded}&commitId={second_id}"
            )))
            .await
            .expect("commit diff response");
        assert_eq!(response.status(), StatusCode::OK);
        let commit_diff = response_json(response).await;
        assert_eq!(commit_diff["data"]["totals"]["files"], 2);

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/branches",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "name": "alternate",
                    "checkout": true
                }),
            ))
            .await
            .expect("create branch response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["current"],
            "alternate"
        );

        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/workspace/git/branches?workspaceRoot={encoded}"
            )))
            .await
            .expect("branches response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["branches"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );

        let response = router(state.clone())
            .oneshot(protected_get_request(&format!(
                "/api/v1/workspace/git/timeline?workspaceRoot={encoded}"
            )))
            .await
            .expect("timeline response");
        assert_eq!(response.status(), StatusCode::OK);
        let timeline = response_json(response).await;
        assert_eq!(timeline["data"]["currentBranch"], "alternate");
        assert_eq!(timeline["data"]["branches"][0]["lane"], 0);
        assert_eq!(timeline["data"]["nodes"].as_array().map(Vec::len), Some(2));

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/jump",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "commitId": baseline_id
                }),
            ))
            .await
            .expect("jump response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["data"]["detached"], true);

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/worldlines",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "fromCommit": baseline_id,
                    "name": "rewrite"
                }),
            ))
            .await
            .expect("create worldline response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["worldline"],
            "rewrite"
        );

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/worldlines/rename",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "name": "rewrite",
                    "newName": "rewrite-v2"
                }),
            ))
            .await
            .expect("rename worldline response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["current"],
            "rewrite-v2"
        );

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/checkout",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "name": "develop"
                }),
            ))
            .await
            .expect("checkout response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["data"]["current"], "develop");

        let response = router(state)
            .oneshot(protected_json_request(
                "/api/v1/workspace/git/worldlines/delete",
                json!({
                    "workspaceRoot": workspace.to_string_lossy(),
                    "name": "rewrite-v2"
                }),
            ))
            .await
            .expect("delete worldline response");
        assert_eq!(response.status(), StatusCode::OK);
        let deleted = response_json(response).await;
        assert_eq!(deleted["data"]["deleted"], "rewrite-v2");
        assert_eq!(deleted["data"]["exclusiveCommits"], 0);
    }

    #[tokio::test]
    async fn rust_project_routes_reject_workspace_outside_fixture_boundary() {
        let root = tempdir().expect("root");
        let outside = tempdir().expect("outside");
        let (state, _) = followup_test_state(root.path());
        let encoded = encode_query_value(outside.path());
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/workspace/git/summary?workspaceRoot={encoded}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .expect("outside request"),
            )
            .await
            .expect("outside response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "workspace_outside_refactor_root"
        );
    }

    #[tokio::test]
    async fn agent_run_diff_and_commit_trust_only_record_workspace_and_change_ledger() {
        let root = tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let other_workspace = root.path().join("other-workspace");
        let home = root.path().join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&other_workspace).expect("other workspace");
        std::fs::create_dir_all(&home).expect("home");
        let workspace = workspace.canonicalize().expect("canonical workspace");
        let other_workspace = other_workspace
            .canonicalize()
            .expect("canonical other workspace");
        let state = AppState::with_paths(
            "test-token",
            home,
            root.path().join("bridge"),
            Some(root.path().to_path_buf()),
            None,
        )
        .expect("state");
        state
            .select_workspace(workspace.clone())
            .expect("select workspace");
        let git = coomi_services::StorydexGit;
        git.initialize(&workspace).expect("initialize git");
        std::fs::write(workspace.join("initial.md"), "initial\n").expect("initial file");
        git.commit_paths(&workspace, ["initial.md"], "初始版本")
            .expect("initial commit");
        std::fs::write(workspace.join("ledger.md"), "ledger change\n").expect("ledger file");
        std::fs::write(workspace.join("unrelated.md"), "unrelated change\n")
            .expect("unrelated file");
        replacement::persist_execution_record_with_events(replacement::ExecutionRecordInput {
            workspace: &workspace,
            session_id: "session",
            trace_id: "trace-ledger",
            prompt: "update ledger",
            status: "completed",
            events: &[
                (
                    "ToolDone".to_owned(),
                    json!({
                        "tool_name": "write_file",
                        "tool_call_id": "call-1",
                        "is_error": false,
                        "arguments": {"path": "ledger.md"}
                    }),
                ),
                ("AgentCompleted".to_owned(), json!({"status": "success"})),
            ],
            reply: "done",
            provider_id: "provider",
            model: "model",
        })
        .expect("persist run");

        let response = router(state.clone())
            .oneshot(protected_get_request(
                "/api/v1/agent/runs/trace-ledger/diff?sessionId=session&changedFiles=unrelated.md&commitHash=deadbeef",
            ))
            .await
            .expect("diff response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["data"]["changedFiles"], json!(["ledger.md"]));
        assert_eq!(body["data"]["changedFileCount"], 1);
        assert_eq!(body["data"]["diffSource"], "working_tree");
        assert_eq!(body["data"]["files"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["data"]["files"][0]["relativePath"], "ledger.md");

        assert!(
            std::process::Command::new("git")
                .args(["add", "--", "unrelated.md"])
                .current_dir(&workspace)
                .status()
                .expect("stage unrelated file")
                .success()
        );
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/agent/runs/trace-ledger/commit?sessionId=session",
                json!({"mode": "manual", "message": "提交账本文件", "sessionId": "session"}),
            ))
            .await
            .expect("staged conflict response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "staged_changes_outside_run"
        );
        assert!(
            std::process::Command::new("git")
                .args(["reset", "--", "unrelated.md"])
                .current_dir(&workspace)
                .status()
                .expect("unstage unrelated file")
                .success()
        );

        let (control_sender, _control_receiver) = tokio::sync::mpsc::channel(1);
        let active_guard = state
            .execution_registry()
            .register(
                "active-trace".to_owned(),
                "session".to_owned(),
                workspace.clone(),
                execution::ExecutionCancellation::default(),
                control_sender,
            )
            .expect("active execution");
        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/agent/runs/trace-ledger/commit?sessionId=session",
                json!({"mode": "manual", "message": "提交账本文件", "sessionId": "session"}),
            ))
            .await
            .expect("active commit response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "execution_running"
        );
        drop(active_guard);

        let response = router(state.clone())
            .oneshot(protected_json_request(
                "/api/v1/agent/runs/trace-ledger/commit?sessionId=session",
                json!({"mode": "manual", "message": "提交账本文件", "sessionId": "session"}),
            ))
            .await
            .expect("commit response");
        assert_eq!(response.status(), StatusCode::OK);
        let committed = response_json(response).await;
        assert_eq!(committed["data"]["created"], true);
        assert_eq!(committed["data"]["changedFiles"], json!(["ledger.md"]));
        let commit_hash = committed["data"]["commitHash"]
            .as_str()
            .expect("commit hash")
            .to_owned();
        assert!(!commit_hash.is_empty());
        let summary = git.summary(&workspace).expect("git summary");
        assert!(
            summary
                .changed_paths
                .iter()
                .any(|path| path == "unrelated.md")
        );
        assert!(!summary.changed_paths.iter().any(|path| path == "ledger.md"));
        let record = replacement::read_record(&workspace, "session", "trace-ledger")
            .expect("read committed run")
            .expect("committed run");
        assert_eq!(record["changeLedger"]["commitHash"], commit_hash);
        assert_eq!(record["changeLedger"]["diffSource"], "commit");

        let response = router(state.clone())
            .oneshot(protected_get_request(
                "/api/v1/agent/runs/missing/diff?sessionId=session&changedFiles=unrelated.md",
            ))
            .await
            .expect("missing diff response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "run_not_found"
        );

        replacement::persist_trace_record(
            &workspace,
            "session",
            &json!({
                "traceId": "workspace-mismatch",
                "sessionId": "session",
                "workspaceRoot": other_workspace,
                "status": "completed",
                "events": [],
                "changeLedger": {
                    "traceId": "workspace-mismatch",
                    "sessionId": "session",
                    "workspaceRoot": other_workspace,
                    "changedFiles": [],
                    "changedFileCount": 0,
                    "commitHash": ""
                },
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z"
            }),
        )
        .expect("mismatch record");
        let response = router(state.clone())
            .oneshot(protected_get_request(
                "/api/v1/agent/runs/workspace-mismatch/diff?sessionId=session",
            ))
            .await
            .expect("mismatch response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "run_workspace_mismatch"
        );

        let corrupt_directory = replacement::session_directory(&workspace, "corrupt");
        std::fs::create_dir_all(&corrupt_directory).expect("corrupt directory");
        std::fs::write(corrupt_directory.join("bad.json"), "{").expect("corrupt record");
        let response = router(state)
            .oneshot(protected_get_request(
                "/api/v1/agent/runs/anything/diff?sessionId=corrupt",
            ))
            .await
            .expect("corrupt history response");
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response_json(response).await["error"]["code"],
            "history_unavailable"
        );
    }

    #[tokio::test]
    async fn task_registry_tracks_in_flight_work() {
        let registry = TaskRegistry::default();
        let guard = registry.begin();
        assert_eq!(registry.active_count(), 1);
        drop(guard);
        assert_eq!(registry.active_count(), 0);
        assert!(registry.wait_for_empty(Duration::from_millis(20)).await);
    }
}
