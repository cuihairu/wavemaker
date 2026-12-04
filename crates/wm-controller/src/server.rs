//! Controller server entry point: binds the Axum API and the gRPC control
//! service and serves until Ctrl-C (WM-0104).

use crate::config::ControllerConfig;
use crate::control::{grpc_auth_interceptor, ControlServiceImpl};
use crate::http;
use crate::persistence;
use crate::state::ControllerState;
use std::sync::Arc;
use tonic::service::InterceptorLayer;
use wm_protocol::control::v1::control_service_server::ControlServiceServer;

/// Run the controller until shutdown is requested. Returns an error when
/// either listener fails to bind.
pub async fn run(config: ControllerConfig) -> anyhow::Result<()> {
    config.validate()?;

    let state = match &config.snapshot_path {
        Some(path) if path.exists() => {
            let snapshot = persistence::load_state_snapshot(path)?;
            let restored = ControllerState::restore(snapshot)
                .map_err(|e| anyhow::anyhow!("controller snapshot restore failed: {e}"))?;
            tracing::info!(path = %path.display(), "controller state restored from snapshot");
            restored
                .with_heartbeat_interval(config.heartbeat_interval_ms)
                .with_snapshot_path(config.snapshot_path.clone())
        }
        Some(path) => {
            tracing::info!(path = %path.display(), "no snapshot found; starting fresh state");
            ControllerState::new_with_snapshot(
                config.heartbeat_interval_ms,
                config.snapshot_path.clone(),
            )
        }
        None => ControllerState::new(config.heartbeat_interval_ms),
    };
    let state = Arc::new(state);

    let grpc = tonic::transport::Server::builder()
        .layer(InterceptorLayer::new(grpc_auth_interceptor(
            config.auth_token.clone(),
        )))
        .add_service(ControlServiceServer::new(ControlServiceImpl {
            state: Arc::clone(&state),
            heartbeat_interval_ms: config.heartbeat_interval_ms,
        }))
        .serve(config.grpc_addr.parse()?);

    let http_task = axum::serve(
        tokio::net::TcpListener::bind(&config.http_addr).await?,
        http::router_with_auth(
            Arc::clone(&state),
            Arc::new(http::HttpAuth {
                token: config.auth_token.clone(),
            }),
        ),
    );

    tracing::info!(
        http_addr = %config.http_addr,
        grpc_addr = %config.grpc_addr,
        "controller starting"
    );

    tokio::select! {
        r = grpc => r?,
        r = http_task => r?,
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("shutdown requested");
        }
    }
    Ok(())
}
