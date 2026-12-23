use crate::agent::{run_coding_agent, AgentConfig, AgentState, AgentStatus};
use crate::deps::DependencyAnalysis;
use crate::diff::{DiffStats, FileDiff};
use crate::git::{DiffMetadata, LoadedDiff};
use crate::openai::{
    AskRequest, OpenAiClient, SummaryState, SummaryStatus,
};
use crate::tree::TreeNode;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{RwLock, Semaphore};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const STYLES_CSS: &str = include_str!("../assets/styles.css");
const APP_JS: &str = include_str!("../assets/app.js");

/// Maximum JSON/HTTP request body size accepted by API endpoints (64 KiB).
pub const MAX_API_BODY_BYTES: usize = 64 * 1024;
/// Maximum allowed character length for `AskRequest.question`.
pub const MAX_ASK_QUESTION_CHARS: usize = 4_000;
/// Maximum allowed conversation history turns in `AskRequest.history`.
pub const MAX_ASK_HISTORY_TURNS: usize = 32;
/// Maximum concurrent in-flight `POST /api/ask` requests.
pub const MAX_CONCURRENT_ASK_REQUESTS: usize = 4;

/// Format a bound `SocketAddr` into an HTTP URL, properly bracketing IPv6 addresses.
pub fn format_server_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

/// Returns true if a bind host string refers to a loopback address (`localhost`, `127.x.x.x`, `::1`).
pub fn is_loopback_bind_host(host: &str) -> bool {
    let normalized = normalize_host_token(host);
    if normalized == "localhost" {
        return true;
    }
    normalized
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn normalize_host_token(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn build_allowed_hosts(configured_host: Option<&str>) -> HashSet<String> {
    let mut allowed = HashSet::from([
        "127.0.0.1".to_string(),
        "localhost".to_string(),
        "::1".to_string(),
    ]);
    if let Some(h) = configured_host {
        let norm = normalize_host_token(h);
        if !norm.is_empty() && norm != "0.0.0.0" && norm != "::" {
            allowed.insert(norm);
        }
    }
    allowed
}

/// Shared server state for all HTTP handlers.
pub struct AppState {
    pub diff: Arc<LoadedDiff>,
    pub deps: Arc<DependencyAnalysis>,
    pub repo_root: PathBuf,
    pub openai: OpenAiClient,
    pub agent_config: AgentConfig,
    pub summary_state: Arc<RwLock<SummaryState>>,
    pub agent_state: Arc<RwLock<AgentState>>,
    pub allowed_hosts: HashSet<String>,
    pub valid_file_paths: HashSet<String>,
    pub ask_semaphore: Arc<Semaphore>,
}

impl AppState {
    pub fn new(
        diff: LoadedDiff,
        deps: DependencyAnalysis,
        repo_root: PathBuf,
        openai: OpenAiClient,
        agent_config: AgentConfig,
    ) -> Arc<Self> {
        Self::new_with_host(diff, deps, repo_root, openai, agent_config, None)
    }

    pub fn new_with_host(
        diff: LoadedDiff,
        deps: DependencyAnalysis,
        repo_root: PathBuf,
        openai: OpenAiClient,
        agent_config: AgentConfig,
        configured_host: Option<&str>,
    ) -> Arc<Self> {
        let summary_initial = SummaryState::initial(openai.config());
        let agent_initial = AgentState::initial(&agent_config);
        let valid_file_paths = diff.files.iter().map(|f| f.path.clone()).collect();
        let allowed_hosts = build_allowed_hosts(configured_host);
        Arc::new(Self {
            diff: Arc::new(diff),
            deps: Arc::new(deps),
            repo_root,
            openai,
            agent_config,
            summary_state: Arc::new(RwLock::new(summary_initial)),
            agent_state: Arc::new(RwLock::new(agent_initial)),
            allowed_hosts,
            valid_file_paths,
            ask_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_ASK_REQUESTS)),
        })
    }
}

/// Non-secret runtime configuration exposed to the browser UI.
#[derive(Debug, Clone, Serialize)]
pub struct PublicConfig {
    pub openai_configured: bool,
    pub openai_model: String,
    pub openai_custom_base_url: bool,
    pub agent_configured: bool,
    pub agent_kind: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffApiResponse {
    pub metadata: DiffMetadata,
    pub stats: DiffStats,
    pub files: Vec<FileDiff>,
    pub tree: Vec<TreeNode>,
    pub config: PublicConfig,
}

#[derive(Debug, Default, Deserialize)]
pub struct SummaryRequest {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

/// Construct the Axum HTTP router with DNS-rebinding/CSRF guards, body limits, security headers,
/// and embedded frontend assets.
pub fn build_router(state: Arc<AppState>) -> Router {
    let api_router = Router::new()
        .route("/api/health", get(api_health))
        .route("/api/diff", get(api_diff))
        .route("/api/dependencies", get(api_dependencies))
        .route("/api/summary", get(api_get_summary).post(api_post_summary))
        .route("/api/ask", post(api_ask))
        .route("/api/agent-insights", get(api_get_agent_insights))
        .route("/api/agent-insights/run", post(api_run_agent_insights))
        .layer(DefaultBodyLimit::max(MAX_API_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            csrf_and_origin_guard,
        ));

    Router::new()
        .route("/", get(serve_index))
        .route("/assets/styles.css", get(serve_css))
        .route("/assets/app.js", get(serve_js))
        .merge(api_router)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            host_validation_guard,
        ))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

fn extract_host_from_header(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c == '/' || c == '@') {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let close = rest.find(']')?;
        let ipv6 = &rest[..close];
        let after = &rest[close + 1..];
        if !after.is_empty() {
            let port_str = after.strip_prefix(':')?;
            if port_str.is_empty() || port_str.parse::<u16>().is_err() {
                return None;
            }
        }
        return Some(ipv6.to_ascii_lowercase());
    }
    if let Some((host, port_str)) = trimmed.split_once(':') {
        if port_str.is_empty() || port_str.contains(':') || port_str.parse::<u16>().is_err() {
            return None;
        }
        return Some(host.to_ascii_lowercase());
    }
    Some(trimmed.to_ascii_lowercase())
}

fn forbidden_json(msg: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorBody {
            error: msg.to_string(),
        }),
    )
        .into_response()
}

async fn host_validation_guard(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(host_hdr) = req.headers().get(header::HOST) else {
        return forbidden_json("Forbidden: missing Host header.");
    };
    let Ok(host_str) = host_hdr.to_str() else {
        return forbidden_json("Forbidden: invalid Host header encoding.");
    };
    let Some(parsed_host) = extract_host_from_header(host_str) else {
        return forbidden_json("Forbidden: malformed Host header.");
    };
    if !state.allowed_hosts.contains(&parsed_host) {
        return forbidden_json("Forbidden: Host header is not in the allowed host list.");
    }
    next.run(req).await
}

async fn csrf_and_origin_guard(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // 1. Reject cross-site fetch metadata
    if let Some(sfs) = req.headers().get("sec-fetch-site") {
        if let Ok(val) = sfs.to_str() {
            if val.trim().eq_ignore_ascii_case("cross-site") {
                return forbidden_json("Forbidden: cross-site API requests are not allowed.");
            }
        }
    }

    // 2. Validate Origin header when present
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let Ok(origin_str) = origin.to_str() else {
            return forbidden_json("Forbidden: invalid Origin header.");
        };
        let Ok(parsed) = Url::parse(origin_str.trim()) else {
            return forbidden_json("Forbidden: untrusted Origin header.");
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return forbidden_json("Forbidden: unsupported Origin scheme.");
        }
        let Some(origin_host) = parsed.host_str().map(normalize_host_token) else {
            return forbidden_json("Forbidden: missing Origin host.");
        };
        if !state.allowed_hosts.contains(&origin_host) {
            return forbidden_json("Forbidden: cross-origin API request rejected.");
        }
    }

    // 3. On POST/state-changing API requests, require either Content-Type: application/json
    //    or custom header `X-Vdiff-Request: 1` so simple cross-origin form/text POSTs are rejected.
    if *req.method() == Method::POST {
        let has_custom_hdr = req
            .headers()
            .get("x-vdiff-request")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim() == "1")
            .unwrap_or(false);
        let has_json_ct = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(';')
                    .next()
                    .map(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
                    .unwrap_or(false)
            })
            .unwrap_or(false);

        if !has_custom_hdr && !has_json_ct {
            return forbidden_json(
                "Forbidden: POST /api/* requires Content-Type: application/json or X-Vdiff-Request: 1.",
            );
        }
    }

    let mut resp = next.run(req).await;
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    resp
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn serve_css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLES_CSS,
    )
        .into_response()
}

async fn serve_js() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
        .into_response()
}

async fn api_health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn api_diff(State(state): State<Arc<AppState>>) -> Json<DiffApiResponse> {
    let openai_cfg = state.openai.config();
    Json(DiffApiResponse {
        metadata: state.diff.metadata.clone(),
        stats: state.diff.stats.clone(),
        files: state.diff.files.clone(),
        tree: state.diff.tree.clone(),
        config: PublicConfig {
            openai_configured: openai_cfg.is_configured(),
            openai_model: openai_cfg.model.clone(),
            openai_custom_base_url: openai_cfg.is_custom_base_url(),
            agent_configured: state.agent_config.is_configured(),
            agent_kind: state.agent_config.kind.map(|k| k.as_str().to_string()),
        },
    })
}

async fn api_dependencies(State(state): State<Arc<AppState>>) -> Json<DependencyAnalysis> {
    Json((*state.deps).clone())
}

async fn api_get_summary(State(state): State<Arc<AppState>>) -> Json<SummaryState> {
    let guard = state.summary_state.read().await;
    Json(guard.clone())
}

async fn api_post_summary(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response {
    let force = if body.is_empty() {
        false
    } else {
        match serde_json::from_slice::<SummaryRequest>(&body) {
            Ok(req) => req.force,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorBody {
                        error: "Invalid JSON payload for /api/summary.".to_string(),
                    }),
                )
                    .into_response();
            }
        }
    };

    if !state.openai.config().is_configured() {
        let mut guard = state.summary_state.write().await;
        guard.status = SummaryStatus::NotConfigured;
        guard.error = Some(
            "OpenAI-compatible API is not configured. Set OPENAI_API_KEY (or pass --openai-api-key / custom --openai-base-url) and restart vdiff."
                .to_string(),
        );
        return (StatusCode::BAD_REQUEST, Json(guard.clone())).into_response();
    }

    // Check and transition SummaryStatus atomically under a single write lock to prevent
    // TOCTOU duplicate OpenAI calls.
    let loading_snapshot = {
        let mut guard = state.summary_state.write().await;
        if !force && guard.status == SummaryStatus::Ready && guard.summary.is_some() {
            return (StatusCode::OK, Json(guard.clone())).into_response();
        }
        if guard.status == SummaryStatus::Loading {
            return (StatusCode::ACCEPTED, Json(guard.clone())).into_response();
        }
        guard.status = SummaryStatus::Loading;
        guard.error = None;
        guard.clone()
    };

    // Run OpenAI generation in a detached background task so client disconnects/reloads
    // can never drop the future and permanently wedge SummaryStatus::Loading.
    let state_bg = Arc::clone(&state);
    tokio::spawn(async move {
        let result = state_bg
            .openai
            .generate_summary(&state_bg.diff, &state_bg.deps)
            .await;

        let mut guard = state_bg.summary_state.write().await;
        match result {
            Ok(summary) => {
                guard.status = SummaryStatus::Ready;
                guard.error = None;
                guard.summary = Some(summary);
            }
            Err(err) => {
                guard.status = SummaryStatus::Error;
                guard.error = Some(err.to_string());
            }
        }
    });

    (StatusCode::ACCEPTED, Json(loading_snapshot)).into_response()
}

async fn api_ask(
    State(state): State<Arc<AppState>>,
    Json(mut req): Json<AskRequest>,
) -> Response {
    if !state.openai.config().is_configured() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "OpenAI-compatible API is not configured. Set OPENAI_API_KEY (or configure a custom OPENAI_BASE_URL for a local model) to ask questions about this diff."
                    .to_string(),
            }),
        )
            .into_response();
    }
    let trimmed_q = req.question.trim();
    if trimmed_q.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "Question must not be empty.".to_string(),
            }),
        )
            .into_response();
    }
    if trimmed_q.chars().count() > MAX_ASK_QUESTION_CHARS {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: format!(
                    "Question exceeds maximum length of {MAX_ASK_QUESTION_CHARS} characters."
                ),
            }),
        )
            .into_response();
    }
    if req.history.len() > MAX_ASK_HISTORY_TURNS {
        let keep_from = req.history.len() - MAX_ASK_HISTORY_TURNS;
        req.history.drain(..keep_from);
    }
    for turn in &mut req.history {
        if turn.content.chars().count() > MAX_ASK_QUESTION_CHARS {
            turn.content = turn.content.chars().take(MAX_ASK_QUESTION_CHARS).collect();
        }
    }

    // Validate focus_file against actual diff file paths
    if let Some(ref raw_focus) = req.focus_file {
        let f = raw_focus.trim();
        if f.is_empty() {
            req.focus_file = None;
        } else if !state.valid_file_paths.contains(f) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    error: "Selected focus_file does not match any changed file in this diff."
                        .to_string(),
                }),
            )
                .into_response();
        } else {
            req.focus_file = Some(f.to_string());
        }
    }

    let _permit = match state.ask_semaphore.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(ErrorBody {
                    error: "Too many concurrent question requests in flight; please wait a moment and try again."
                        .to_string(),
                }),
            )
                .into_response();
        }
    };

    match state
        .openai
        .ask_question(&state.diff, &state.deps, &req)
        .await
    {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(ErrorBody {
                error: err.to_string(),
            }),
        )
            .into_response(),
    }
}

async fn api_get_agent_insights(State(state): State<Arc<AppState>>) -> Json<AgentState> {
    let guard = state.agent_state.read().await;
    Json(guard.clone())
}

async fn api_run_agent_insights(State(state): State<Arc<AppState>>) -> Response {
    if !state.agent_config.is_configured() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "No coding agent configured. Launch vdiff with `--agent agy` or `--agent pi`."
                    .to_string(),
            }),
        )
            .into_response();
    }

    let current = trigger_agent_run(state).await;
    (StatusCode::ACCEPTED, Json(current)).into_response()
}

/// Start an asynchronous background run of the configured coding agent if not already running.
pub async fn trigger_agent_run(state: Arc<AppState>) -> AgentState {
    if !state.agent_config.is_configured() {
        return state.agent_state.read().await.clone();
    }

    {
        let mut guard = state.agent_state.write().await;
        if guard.status == AgentStatus::Running {
            return guard.clone();
        }
        guard.status = AgentStatus::Running;
        guard.started_at = Some(Utc::now().to_rfc3339());
        guard.completed_at = None;
        guard.error = None;
    }

    let state_bg = Arc::clone(&state);
    tokio::spawn(async move {
        let result = run_coding_agent(
            &state_bg.agent_config,
            &state_bg.repo_root,
            &state_bg.diff,
            &state_bg.deps,
        )
        .await;

        let mut guard = state_bg.agent_state.write().await;
        guard.completed_at = Some(Utc::now().to_rfc3339());
        match result {
            Ok(report) => {
                guard.status = AgentStatus::Completed;
                guard.error = None;
                guard.report = Some(report);
            }
            Err(err) => {
                guard.status = AgentStatus::Failed;
                guard.error = Some(err.to_string());
            }
        }
    });

    state.agent_state.read().await.clone()
}
