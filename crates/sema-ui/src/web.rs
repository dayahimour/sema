//! Embedded Pure-Rust Axum Web UI bound strictly to `127.0.0.1` with live SSE updates.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use sema_core::ipc::{
    CreateHandoffParams, IpcPayload, IpcRequest, ListHandoffsParams, LogNoteParams,
    RegisterAgentParams, ShowHandoffParams, UnlockLeaseParams, WorkspaceStatusParams,
};
use sema_core::{Result, SemaError};
use sema_daemon::DaemonClient;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::IntervalStream;
use tracing::info;

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

/// Configuration for the local embedded Web UI server.
#[derive(Debug, Clone)]
pub struct WebUiConfig {
    pub port: u16,
    pub workspace_path: String,
}

#[derive(Clone)]
struct WebState {
    daemon: DaemonClient,
    workspace_path: String,
    dashboard_agent_id: Arc<Mutex<Option<String>>>,
}

impl WebState {
    async fn ensure_dashboard_agent(&self) -> std::result::Result<String, String> {
        let mut guard = self.dashboard_agent_id.lock().await;
        if let Some(id) = guard.clone() {
            return Ok(id);
        }
        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::RegisterAgent(RegisterAgentParams {
                workspace_path: self.workspace_path.clone(),
                client_name: "dashboard".to_string(),
                task: Some("Human operator Web UI".to_string()),
                worktree_path: None,
                pid: Some(std::process::id()),
                agent_id: None,
            }))
            .await
            .map_err(|e| e.to_string())?;

        match payload {
            IpcPayload::RegisterAgent(res) => {
                *guard = Some(res.agent_id.clone());
                Ok(res.agent_id)
            }
            other => Err(format!("unexpected daemon payload: {other:?}")),
        }
    }
}

/// Builds the Axum router serving the embedded Web Dashboard and JSON/SSE APIs.
pub fn build_router(daemon: DaemonClient, workspace_path: String) -> Router {
    let state = WebState {
        daemon,
        workspace_path,
        dashboard_agent_id: Arc::new(Mutex::new(None)),
    };

    Router::new()
        .route("/", get(serve_index))
        .route("/api/status", get(api_status))
        .route("/api/events", get(api_sse_events))
        .route("/api/leases/unlock", post(api_unlock_lease))
        .route("/api/notes", post(api_log_note))
        .route(
            "/api/handoffs",
            get(api_list_handoffs).post(api_create_handoff),
        )
        .route("/api/handoffs/{id}", get(api_show_handoff))
        .with_state(state)
}

/// Starts the local Web UI HTTP server strictly on `127.0.0.1:<port>` until `Ctrl+C`.
pub async fn run_web_ui(daemon: DaemonClient, config: WebUiConfig) -> Result<()> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.port);
    let listener = TcpListener::bind(addr).await?;
    let bound_addr = listener.local_addr()?;

    println!("Sema Web UI running at http://{bound_addr}");
    println!("Workspace: {}", config.workspace_path);
    println!("Press Ctrl+C to stop.");
    info!(%bound_addr, workspace = %config.workspace_path, "sema web ui listening");

    let app = build_router(daemon, config.workspace_path);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|err| SemaError::Ipc(format!("web UI server error: {err}")))?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn serve_index() -> Html<&'static str> {
    Html(DASHBOARD_HTML)
}

async fn api_status(State(state): State<WebState>) -> impl IntoResponse {
    match fetch_status_json(&state).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": msg })),
        )
            .into_response(),
    }
}

async fn api_sse_events(
    State(state): State<WebState>,
) -> Sse<impl tokio_stream::Stream<Item = std::result::Result<Event, Infallible>>> {
    let interval = tokio::time::interval(Duration::from_millis(1500));
    let stream = IntervalStream::new(interval).then(move |_| {
        let st = state.clone();
        async move {
            let payload = match fetch_status_json(&st).await {
                Ok(val) => val.to_string(),
                Err(err) => json!({ "error": err }).to_string(),
            };
            Ok(Event::default().event("status").data(payload))
        }
    });

    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
struct UnlockBody {
    lease_id: Option<String>,
    path_pattern: Option<String>,
    #[serde(default)]
    force_all: bool,
}

async fn api_unlock_lease(
    State(state): State<WebState>,
    Json(body): Json<UnlockBody>,
) -> impl IntoResponse {
    let req = IpcRequest::UnlockLease(UnlockLeaseParams {
        workspace_path: if body.lease_id.is_some() {
            None
        } else {
            Some(state.workspace_path.clone())
        },
        lease_id: body.lease_id,
        path_pattern: body.path_pattern,
        force_all: body.force_all,
    });

    match state.daemon.send_or_autostart(&req).await {
        Ok(IpcPayload::UnlockLease(res)) => (StatusCode::OK, Json(json!(res))).into_response(),
        Ok(other) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("unexpected payload: {other:?}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct NoteBody {
    summary: String,
    #[serde(default)]
    paths: Vec<String>,
}

async fn api_log_note(
    State(state): State<WebState>,
    Json(body): Json<NoteBody>,
) -> impl IntoResponse {
    let agent_id = match state.ensure_dashboard_agent().await {
        Ok(id) => id,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response();
        }
    };

    let req = IpcRequest::LogNote(LogNoteParams {
        agent_id,
        workspace_path: state.workspace_path.clone(),
        summary: body.summary,
        paths: body.paths,
    });

    match state.daemon.send_or_autostart(&req).await {
        Ok(IpcPayload::LogNote(res)) => (StatusCode::OK, Json(json!(res))).into_response(),
        Ok(other) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("unexpected payload: {other:?}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_list_handoffs(State(state): State<WebState>) -> impl IntoResponse {
    let req = IpcRequest::ListHandoffs(ListHandoffsParams {
        workspace_path: state.workspace_path.clone(),
        include_all: true,
    });
    match state.daemon.send_or_autostart(&req).await {
        Ok(IpcPayload::ListHandoffs(res)) => (StatusCode::OK, Json(json!(res))).into_response(),
        Ok(other) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("unexpected payload: {other:?}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_show_handoff(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let handoff_id = if id == "latest" { None } else { Some(id) };
    let req = IpcRequest::ShowHandoff(ShowHandoffParams {
        workspace_path: state.workspace_path.clone(),
        handoff_id,
    });
    match state.daemon.send_or_autostart(&req).await {
        Ok(IpcPayload::ShowHandoff(res)) => (StatusCode::OK, Json(json!(res))).into_response(),
        Ok(other) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("unexpected payload: {other:?}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct CreateHandoffBody {
    title: String,
    goal: String,
    #[serde(default)]
    completed: Vec<String>,
    #[serde(default)]
    remaining: Vec<String>,
    #[serde(default)]
    blockers: Vec<String>,
    resume_prompt: String,
    to_client_hint: Option<String>,
}

async fn api_create_handoff(
    State(state): State<WebState>,
    Json(body): Json<CreateHandoffBody>,
) -> impl IntoResponse {
    let req = IpcRequest::CreateHandoff(CreateHandoffParams {
        agent_id: None,
        workspace_path: state.workspace_path.clone(),
        from_client: "dashboard".to_string(),
        title: body.title,
        goal: body.goal,
        completed: body.completed,
        remaining: body.remaining,
        blockers: body.blockers,
        resume_prompt: body.resume_prompt,
        to_client_hint: body.to_client_hint,
        touched_files: Vec::new(),
        release_my_leases: false,
    });
    match state.daemon.send_or_autostart(&req).await {
        Ok(IpcPayload::CreateHandoff(res)) => {
            (StatusCode::CREATED, Json(json!(res))).into_response()
        }
        Ok(other) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("unexpected payload: {other:?}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn fetch_status_json(state: &WebState) -> std::result::Result<Value, String> {
    let payload = state
        .daemon
        .send_or_autostart(&IpcRequest::WorkspaceStatus(WorkspaceStatusParams {
            workspace_path: state.workspace_path.clone(),
            include_recent_activity: 30,
            agent_id: None,
        }))
        .await
        .map_err(|e| e.to_string())?;

    match payload {
        IpcPayload::WorkspaceStatus(status) => {
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        other => Err(format!("unexpected daemon payload: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use sema_core::{RuntimePaths, SemaConfig};
    use sema_daemon::DaemonServer;

    use super::*;

    #[tokio::test]
    async fn web_ui_serves_dashboard_html_and_live_status_json() -> Result<()> {
        let runtime_dir = tempfile::tempdir()?;
        let ws_dir = tempfile::tempdir()?;
        let ws_path = std::fs::canonicalize(ws_dir.path())?
            .to_string_lossy()
            .to_string();

        let paths = RuntimePaths::from_dir(runtime_dir.path());
        let daemon_handle = DaemonServer::new(paths.clone(), SemaConfig::default())
            .spawn_background()
            .await?;

        let router = build_router(DaemonClient::new(paths), ws_path.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // Raw HTTP/1.1 GET / and GET /api/status using tokio TcpStream (zero extra test deps).
        let html_resp = http_get(addr, "/").await?;
        assert!(html_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(html_resp.contains("Sema Control Plane"));

        let api_resp = http_get(addr, "/api/status").await?;
        assert!(api_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(api_resp.contains(&ws_path));

        server_task.abort();
        daemon_handle.shutdown().await?;
        Ok(())
    }

    async fn http_get(addr: SocketAddr, path: &str) -> Result<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        Ok(String::from_utf8_lossy(&buf).to_string())
    }
}
