//! HTTP API server (axum).

use crate::agent::Agent;
use crate::config::Config;
use crate::hardware::HardwareInfo;
use crate::localai::deploy;
use crate::session::SessionStore;
use axum::extract::{Json, Path, State};
use axum::routing::{get, post};
use axum::{Router, http::StatusCode};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
struct AppState {
    config: Config,
    agent: Arc<Mutex<Agent>>,
    sessions: SessionStore,
    local_deployment: Arc<Mutex<Option<crate::LocalDeployment>>>,
    local_server: Arc<Mutex<Option<crate::LocalServer>>>,
}

#[derive(Serialize)]
struct SaveSessionResponse {
    status: String,
    session_id: String,
}

#[derive(Serialize)]
struct ListSessionsResponse {
    sessions: Vec<String>,
}

#[derive(Serialize)]
struct LoadSessionResponse {
    status: String,
    session_id: String,
    message_count: usize,
}

#[derive(Deserialize)]
struct ChatRequest {
    message: String,
}

#[derive(Serialize)]
struct ChatResponse {
    reply: String,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    model: String,
}

#[derive(Serialize)]
struct HardwareResponse {
    cpu_cores: usize,
    total_ram_mb: u64,
    gpu_name: Option<String>,
    gpu_vram_mb: Option<u64>,
    model_budget_mb: u64,
    recommended: Option<String>,
}

#[derive(Deserialize, Default)]
struct DeployRequest {
    #[serde(default)]
    model: Option<String>,
}

#[derive(Serialize)]
struct DeployResponse {
    status: String,
    model: Option<String>,
    endpoint: Option<String>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct SpawnRequest {
    task: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
}

#[derive(Serialize)]
struct SpawnResponse {
    reply: String,
    depth: usize,
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        model: state.config.model.clone(),
    })
}

async fn chat(
    State(state): State<AppState>,
    Json(req): Json<ChatRequest>,
) -> Result<Json<ChatResponse>, (StatusCode, String)> {
    let mut agent = state.agent.lock().await;
    match agent.chat(&req.message).await {
        Ok(reply) => Ok(Json(ChatResponse { reply })),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

async fn hardware() -> Json<HardwareResponse> {
    let hw = HardwareInfo::detect();
    let rec = crate::localai::catalog::recommend(&hw).map(|m| m.name.to_string());
    Json(HardwareResponse {
        cpu_cores: hw.cpu_cores,
        total_ram_mb: hw.total_ram_mb,
        gpu_name: hw.gpu.as_ref().map(|g| g.name.clone()),
        gpu_vram_mb: hw.gpu.as_ref().map(|g| g.vram_mb),
        model_budget_mb: hw.model_budget_mb(),
        recommended: rec,
    })
}

async fn deploy_local_ai(
    State(state): State<AppState>,
    Json(req): Json<DeployRequest>,
) -> Result<Json<DeployResponse>, (StatusCode, String)> {
    {
        let dep = state.local_deployment.lock().await;
        if let Some(d) = dep.as_ref() {
            return Ok(Json(DeployResponse {
                status: "already_deployed".into(),
                model: Some(d.model.clone()),
                endpoint: Some(d.endpoint.clone()),
                message: None,
            }));
        }
    }

    match deploy::deploy(req.model.as_deref()).await {
        Ok((deployment, server)) => {
            let endpoint = deployment.endpoint.clone();
            let model = deployment.model.clone();
            *state.local_deployment.lock().await = Some(deployment);
            *state.local_server.lock().await = Some(server);
            Ok(Json(DeployResponse {
                status: "deployed".into(),
                model: Some(model),
                endpoint: Some(endpoint),
                message: Some("Set OPENAI_BASE_URL=<endpoint>/v1 to use it.".into()),
            }))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

async fn spawn(
    State(state): State<AppState>,
    Json(req): Json<SpawnRequest>,
) -> Result<Json<SpawnResponse>, (StatusCode, String)> {
    let mut override_config = None;
    if req.model.is_some() || req.base_url.is_some() || req.api_key.is_some() {
        let mut cfg = state.config.clone();
        if let Some(m) = req.model {
            cfg.model = m;
        }
        if let Some(u) = req.base_url {
            cfg.base_url = u;
        }
        if let Some(k) = req.api_key {
            cfg.api_key = k;
        }
        override_config = Some(cfg);
    }

    // Spawn from a short-lived parent handle capturing depth.
    let agent = state.agent.lock().await;
    let depth = agent.depth();
    drop(agent);
    // Use a fresh parent agent at current depth to delegate.
    let parent = Agent::new_with_depth(
        state.config.clone(),
        depth,
        crate::agent::subagent::DEFAULT_MAX_SUBAGENT_DEPTH,
    );
    match parent.spawn_subagent(&req.task, override_config).await {
        Ok(reply) => Ok(Json(SpawnResponse {
            reply,
            depth: depth + 1,
        })),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

async fn list_sessions(State(state): State<AppState>) -> Json<ListSessionsResponse> {
    match state.sessions.list() {
        Ok(sessions) => Json(ListSessionsResponse { sessions }),
        Err(_) => Json(ListSessionsResponse {
            sessions: Vec::new(),
        }),
    }
}

async fn save_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<SaveSessionResponse>, (StatusCode, String)> {
    let mut agent = state.agent.lock().await;
    agent.bind_session(&session_id);
    agent
        .save_session()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(SaveSessionResponse {
        status: "saved".into(),
        session_id,
    }))
}

async fn load_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<LoadSessionResponse>, (StatusCode, String)> {
    let mut agent = state.agent.lock().await;
    agent
        .load_session(&session_id)
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;
    let count = agent.messages_len();
    Ok(Json(LoadSessionResponse {
        status: "loaded".into(),
        session_id,
        message_count: count,
    }))
}

pub async fn run(config: Config, host: String, port: u16) -> anyhow::Result<()> {
    let agent = Agent::new(config.clone());
    let state = AppState {
        config: config.clone(),
        agent: Arc::new(Mutex::new(agent)),
        sessions: SessionStore::new(),
        local_deployment: Arc::new(Mutex::new(None)),
        local_server: Arc::new(Mutex::new(None)),
    };

    let app = Router::new()
        .route("/health", get(health))
        .route("/chat", post(chat))
        .route("/hardware", get(hardware))
        .route("/deploy-local-ai", post(deploy_local_ai))
        .route("/spawn", post(spawn))
        .route("/sessions", get(list_sessions))
        .route("/session/{id}/save", post(save_session))
        .route("/session/{id}/load", post(load_session))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    tracing::info!(%addr, "Natalie server listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
