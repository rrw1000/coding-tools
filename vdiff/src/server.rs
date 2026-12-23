use crate::agent::{run_coding_agent, AgentConfig, AgentState, AgentStatus};
use crate::deps::DependencyAnalysis;
use crate::diff::{DiffStats, FileDiff};
use crate::git::{DiffMetadata, LoadedDiff};
use crate::openai::{
    AskRequest, OpenAiClient, SummaryState, SummaryStatus,
};
use crate::tree::TreeNode;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const STYLES_CSS: &str = include_str!("../assets/styles.css");
const APP_JS: &str = include_str!("../assets/app.js");

/// Shared server state for all HTTP handlers.
pub struct AppState {
    pub diff: Arc<LoadedDiff>,
    pub deps: Arc<DependencyAnalysis>,
    pub repo_root: PathBuf,
    pub openai: OpenAiClient,
    pub agent_config: AgentConfig,
    pub summary_state: Arc<RwLock<SummaryState>>,
    pub agent_state: Arc<RwLock<AgentState>>,
}

impl AppState {
    pub fn new(
        diff: LoadedDiff,
        deps: DependencyAnalysis,
        repo_root: PathBuf,
        openai: OpenAiClient,
        agent_config: AgentConfig,
    ) -> Arc<Self> {
        let summary_initial = SummaryState::initial(openai.config());
        let agent_initial = AgentState::initial(&agent_config);
        Arc::new(Self {
            diff: Arc::new(diff),
            deps: Arc::new(deps),
            repo_root,
            openai,
            agent_config,
            summary_state: Arc::new(RwLock::new(summary_initial)),
            agent_state: Arc::new(RwLock::new(agent_initial)),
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

/// Construct the Axum HTTP router with security headers and embedded frontend assets.
pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/assets/styles.css", get(serve_css))
        .route("/assets/app.js", get(serve_js))
        .route("/api/health", get(api_health))
        .route("/api/diff", get(api_diff))
        .route("/api/dependencies", get(api_dependencies))
        .route("/api/summary", get(api_get_summary).post(api_post_summary))
        .route("/api/ask", post(api_ask))
        .route("/api/agent-insights", get(api_get_agent_insights))
        .route("/api/agent-insights/run", post(api_run_agent_insights))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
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
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'",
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
        serde_json::from_slice::<SummaryRequest>(&body)
            .map(|req| req.force)
            .unwrap_or(false)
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

    {
        let guard = state.summary_state.read().await;
        if !force && guard.status == SummaryStatus::Ready && guard.summary.is_some() {
            return (StatusCode::OK, Json(guard.clone())).into_response();
        }
        if guard.status == SummaryStatus::Loading {
            return (StatusCode::ACCEPTED, Json(guard.clone())).into_response();
        }
    }

    {
        let mut guard = state.summary_state.write().await;
        guard.status = SummaryStatus::Loading;
        guard.error = None;
    }

    match state
        .openai
        .generate_summary(&state.diff, &state.deps)
        .await
    {
        Ok(summary) => {
            let mut guard = state.summary_state.write().await;
            guard.status = SummaryStatus::Ready;
            guard.error = None;
            guard.summary = Some(summary);
            (StatusCode::OK, Json(guard.clone())).into_response()
        }
        Err(err) => {
            let mut guard = state.summary_state.write().await;
            guard.status = SummaryStatus::Error;
            guard.error = Some(err.to_string());
            (StatusCode::BAD_GATEWAY, Json(guard.clone())).into_response()
        }
    }
}

async fn api_ask(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AskRequest>,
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
    if req.question.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "Question must not be empty.".to_string(),
            }),
        )
            .into_response();
    }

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
