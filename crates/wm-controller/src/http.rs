//! Axum HTTP surface: `GET /healthz`, `GET /api/v1/status` (WM-0104) and
//! the run endpoints behind `wm run` / `wm stop` (WM-0111).

use crate::state::{ControllerState, RunEntry};
use axum::{
    extract::{Path, Request, State},
    http::{header::AUTHORIZATION, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, Serialize, serde::Deserialize)]
pub struct WorkerStatus {
    pub worker_id: String,
    pub generation: u64,
    pub capabilities: Vec<String>,
    pub adapter_version: String,
    pub runtime_version: String,
    pub seconds_since_heartbeat: u64,
}

#[derive(Debug, Serialize, serde::Deserialize)]
pub struct StatusResponse {
    pub status: String,
    pub protocol_version: u32,
    pub worker_count: usize,
    pub expired_workers: Vec<String>,
    pub workers: Vec<WorkerStatus>,
    pub runs: Vec<RunEntry>,
}

/// Request body for `POST /api/v1/runs`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct CreateRunRequest {
    /// Optional caller-pinned swell id; the controller assigns one otherwise.
    #[serde(default)]
    pub swell_id: Option<String>,
    /// Spectrum config path this run is based on (already validated by
    /// `wm validate` on the client side).
    #[serde(default)]
    pub spectrum_path: String,
}

/// Bearer token shared with the gRPC interceptor. `None` is only valid
/// for a loopback-bound controller (enforced by `ControllerConfig`).
#[derive(Clone, Default)]
pub struct HttpAuth {
    pub token: Option<String>,
}

async fn require_token(
    State(auth): State<Arc<HttpAuth>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let Some(expected) = &auth.token else {
        return Ok(next.run(request).await);
    };
    let expected = format!("Bearer {expected}");
    let provided = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if provided == Some(expected.as_str()) {
        Ok(next.run(request).await)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

/// Test/dev router without authentication.
pub fn router(state: Arc<ControllerState>) -> Router {
    router_with_auth(state, Arc::new(HttpAuth::default()))
}

/// Production router: read-only health/status stay open; every mutating
/// endpoint requires the configured bearer token when one is set.
pub fn router_with_auth(state: Arc<ControllerState>, auth: Arc<HttpAuth>) -> Router {
    let protected = Router::new()
        .route("/api/v1/runs", post(create_run))
        .route("/api/v1/runs/{run_id}", get(get_run))
        .route("/api/v1/runs/{run_id}/stop", post(stop_run))
        .layer(middleware::from_fn_with_state(auth, require_token));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/v1/status", get(status))
        .merge(protected)
        .with_state(state)
}

/// Identifiers are used in log lines and run paths: reject separators,
/// control characters and unbounded input before they reach either.
fn valid_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn valid_spectrum_path(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && value.chars().all(|c| !c.is_control())
}

async fn healthz() -> &'static str {
    "ok"
}

async fn status(State(state): State<Arc<ControllerState>>) -> Json<StatusResponse> {
    let workers: Vec<WorkerStatus> = state
        .workers()
        .into_iter()
        .map(|w| WorkerStatus {
            seconds_since_heartbeat: w.last_heartbeat.elapsed().as_secs(),
            worker_id: w.worker_id,
            generation: w.generation,
            capabilities: w.capabilities,
            adapter_version: w.adapter_version,
            runtime_version: w.runtime_version,
        })
        .collect();
    Json(StatusResponse {
        status: "running".to_string(),
        protocol_version: wm_protocol::PROTOCOL_VERSION,
        worker_count: workers.len(),
        expired_workers: state.expired_workers(),
        workers,
        runs: state.runs(),
    })
}

async fn create_run(
    State(state): State<Arc<ControllerState>>,
    Json(req): Json<CreateRunRequest>,
) -> Result<(StatusCode, Json<RunEntry>), StatusCode> {
    if req
        .swell_id
        .as_deref()
        .map(|id| !valid_segment(id))
        .unwrap_or(false)
        || !valid_spectrum_path(&req.spectrum_path)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let entry = state.create_run(req.swell_id, req.spectrum_path);
    state
        .persist()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    tracing::info!(
        run_id = %entry.run_id,
        swell_id = %entry.swell_id,
        spectrum_path = %entry.spectrum_path,
        "run created"
    );
    Ok((StatusCode::CREATED, Json(entry)))
}

async fn get_run(
    State(state): State<Arc<ControllerState>>,
    Path(run_id): Path<String>,
) -> Result<Json<RunEntry>, StatusCode> {
    if !valid_segment(&run_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    state.run(&run_id).map(Json).ok_or(StatusCode::NOT_FOUND)
}

async fn stop_run(
    State(state): State<Arc<ControllerState>>,
    Path(run_id): Path<String>,
) -> Result<(StatusCode, Json<RunEntry>), StatusCode> {
    if !valid_segment(&run_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let entry = state.stop_run(&run_id).ok_or(StatusCode::NOT_FOUND)?;
    state
        .persist()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    tracing::info!(run_id = %entry.run_id, "run stopped");
    Ok((StatusCode::OK, Json(entry)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn healthz_returns_ok() {
        let app = router(Arc::new(ControllerState::new(5000)));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"ok");
    }

    #[tokio::test]
    async fn status_lists_registered_workers() {
        let state = Arc::new(ControllerState::new(5000));
        state.register(
            "worker-a",
            vec!["native".into()],
            "0.1".into(),
            "0.1".into(),
        );
        let app = router(state);

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed: StatusResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.status, "running");
        assert_eq!(parsed.protocol_version, wm_protocol::PROTOCOL_VERSION);
        assert_eq!(parsed.worker_count, 1);
        assert_eq!(parsed.workers[0].worker_id, "worker-a");
        assert!(parsed.expired_workers.is_empty());
    }

    #[tokio::test]
    async fn unknown_route_is_404() {
        let app = router(Arc::new(ControllerState::new(5000)));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    fn json_body(value: &impl Serialize) -> Body {
        Body::from(serde_json::to_vec(value).unwrap())
    }

    #[tokio::test]
    async fn run_lifecycle_create_get_stop() {
        let state = Arc::new(ControllerState::new(5000));

        // Create: 201 with an assigned run/swell id.
        let app = router(Arc::clone(&state));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("content-type", "application/json")
                    .body(json_body(&CreateRunRequest {
                        swell_id: None,
                        spectrum_path: "spectrum.yaml".into(),
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let created: RunEntry = serde_json::from_slice(&body).unwrap();
        assert_eq!(created.run_id, "run-1");
        assert_eq!(created.swell_id, "swell-0001");
        assert_eq!(created.state, crate::state::RunState::Created);

        // Fetch by id.
        let app = router(Arc::clone(&state));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/v1/runs/{}", created.run_id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // Stop: flips to stopped.
        let app = router(Arc::clone(&state));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/runs/{}/stop", created.run_id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let stopped: RunEntry = serde_json::from_slice(&body).unwrap();
        assert_eq!(stopped.state, crate::state::RunState::Stopped);

        // Status now lists the run.
        let app = router(state);
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed: StatusResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.runs.len(), 1);
        assert_eq!(parsed.runs[0].state, crate::state::RunState::Stopped);
    }

    #[tokio::test]
    async fn unknown_run_is_404() {
        let state = Arc::new(ControllerState::new(5000));

        let app = router(Arc::clone(&state));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/runs/run-404")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);

        let app = router(state);
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs/run-404/stop")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn bearer_token_guards_mutations_but_not_healthz() {
        let state = Arc::new(ControllerState::new(5000));
        let auth = Arc::new(HttpAuth {
            token: Some("secret".into()),
        });
        let app = router_with_auth(Arc::clone(&state), Arc::clone(&auth));
        let unauthorized = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("content-type", "application/json")
                    .body(json_body(&CreateRunRequest::default()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let app = router_with_auth(Arc::clone(&state), auth);
        let authorized = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer secret")
                    .body(json_body(&CreateRunRequest {
                        spectrum_path: "spectrum.yaml".into(),
                        ..CreateRunRequest::default()
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authorized.status(), StatusCode::CREATED);

        let app = router(state);
        let health = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn malformed_ids_and_paths_are_rejected() {
        let app = router(Arc::new(ControllerState::new(5000)));
        let bad = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("content-type", "application/json")
                    .body(json_body(&CreateRunRequest {
                        swell_id: Some("../escape".into()),
                        spectrum_path: "spectrum.yaml".into(),
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let bad_path = router(Arc::new(ControllerState::new(5000)))
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/runs/%2e%2e%2fsecret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_path.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn stop_is_idempotent() {
        let state = Arc::new(ControllerState::new(5000));
        let entry = state.create_run(None, "spectrum.yaml".into());

        for _ in 0..2 {
            let app = router(Arc::clone(&state));
            let resp = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/api/v1/runs/{}/stop", entry.run_id))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let run: RunEntry = serde_json::from_slice(&body).unwrap();
            assert_eq!(run.state, crate::state::RunState::Stopped);
        }
    }
}
