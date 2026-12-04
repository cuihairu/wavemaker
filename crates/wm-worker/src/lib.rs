//! Wavemaker worker (WM-0105): gRPC client that registers with the
//! controller and sends heartbeats until shutdown.
//!
//! Role convention (proto/control/v1/control_service.proto): the controller
//! hosts `ControlService`; the worker is the client.

use anyhow::{bail, Context};
use std::time::Duration;
use tokio::sync::watch;
use tonic::transport::Channel;

pub mod backend;
pub mod fault;
use wm_protocol::common::v1::ErrorCode;
use wm_protocol::control::v1::control_service_client::ControlServiceClient;
use wm_protocol::control::v1::{HeartbeatRequest, RegisterWorkerRequest, WorkerLoad};
use wm_protocol::PROTOCOL_VERSION;

/// Worker identity and connection options.
#[derive(Debug, Clone)]
pub struct WorkerOptions {
    /// Controller control-plane endpoint, e.g. `http://127.0.0.1:7601`.
    pub controller_endpoint: String,
    pub worker_id: String,
    pub capabilities: Vec<String>,
    pub adapter_version: String,
    pub runtime_version: String,
    /// Requested heartbeat period; the controller's granted interval from
    /// registration wins if smaller. Must be non-zero.
    pub heartbeat_interval_ms: u64,
    /// Optional bearer token matching the controller's
    /// `WM_CONTROLLER_AUTH_TOKEN`. Required for non-loopback controllers.
    pub auth_token: Option<String>,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            controller_endpoint: "http://127.0.0.1:7601".into(),
            worker_id: "worker-0".into(),
            capabilities: vec!["native".into()],
            adapter_version: env!("CARGO_PKG_VERSION").into(),
            runtime_version: env!("CARGO_PKG_VERSION").into(),
            heartbeat_interval_ms: 5000,
            auth_token: None,
        }
    }
}

/// Connected worker session.
pub struct WorkerSession {
    client: ControlServiceClient<Channel>,
    worker_id: String,
    generation: u64,
    interval: Duration,
    options: WorkerOptions,
}

impl WorkerSession {
    fn authenticated<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        if let Some(token) = &self.options.auth_token {
            request.metadata_mut().insert(
                "authorization",
                format!("Bearer {token}")
                    .parse()
                    .expect("bearer token is valid metadata"),
            );
        }
        request
    }

    /// Connect and register; refuses to start on protocol-version mismatch
    /// or registration failure (WM-0013 §2.3: no silent degradation).
    pub async fn connect(options: &WorkerOptions) -> anyhow::Result<Self> {
        if options.heartbeat_interval_ms == 0 {
            bail!("heartbeat_interval_ms must be greater than zero");
        }
        let client = ControlServiceClient::connect(options.controller_endpoint.clone())
            .await
            .with_context(|| {
                format!(
                    "connecting to controller at {}",
                    options.controller_endpoint
                )
            })?;

        let mut client = client;
        let mut request = tonic::Request::new(RegisterWorkerRequest {
            worker_id: options.worker_id.clone(),
            protocol_version: PROTOCOL_VERSION,
            adapter_version: options.adapter_version.clone(),
            runtime_version: options.runtime_version.clone(),
            capabilities: options.capabilities.clone(),
        });
        if let Some(token) = &options.auth_token {
            request.metadata_mut().insert(
                "authorization",
                format!("Bearer {token}")
                    .parse()
                    .expect("bearer token is valid metadata"),
            );
        }
        let resp = client.register_worker(request).await?.into_inner();

        let result = resp
            .result
            .context("registration response missing result")?;
        if result.code() != ErrorCode::Ok {
            bail!(
                "registration refused: code={:?} reason={} detail={}",
                result.code(),
                result.reason_code,
                result.detail
            );
        }

        let granted = u64::from(resp.heartbeat_interval_ms).min(options.heartbeat_interval_ms);
        if granted == 0 {
            bail!("controller granted a zero heartbeat interval; refusing to busy-loop");
        }
        tracing::info!(
            worker_id = %options.worker_id,
            generation = resp.generation,
            heartbeat_interval_ms = granted,
            "worker registered"
        );

        Ok(Self {
            client,
            worker_id: options.worker_id.clone(),
            generation: resp.generation,
            interval: Duration::from_millis(granted),
            options: options.clone(),
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Send one heartbeat. Returns false when the controller no longer
    /// accepts this worker (lease expired / stale generation).
    pub async fn heartbeat(&mut self, load: WorkerLoad) -> anyhow::Result<bool> {
        let request = self.authenticated(HeartbeatRequest {
            worker_id: self.worker_id.clone(),
            generation: self.generation,
            load: Some(load),
        });
        let resp = self.client.heartbeat(request).await?.into_inner();
        let result = resp.result.context("heartbeat response missing result")?;
        if result.code() != ErrorCode::Ok && result.code() != ErrorCode::NotFound {
            tracing::warn!(
                code = ?result.code(),
                reason = %result.reason_code,
                "heartbeat rejected"
            );
        }
        Ok(resp.accepted)
    }
}

/// Run the heartbeat loop until `shutdown` flips to true (WM-0105 stub).
async fn backoff(shutdown: &mut watch::Receiver<bool>, failures: u32) {
    let ms = (50u64 << failures.min(6)).min(5_000);
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
        _ = shutdown.changed() => {}
    }
}

/// Run the heartbeat loop until `shutdown` flips to true. Transient
/// transport errors are retried with bounded backoff instead of killing
/// the worker; a rejected heartbeat (controller restart or stale
/// generation) triggers a fresh registration with a new generation.
pub async fn run(
    options: WorkerOptions,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let worker_id = options.worker_id.clone();
    let mut session = WorkerSession::connect(&options).await?;
    let mut failures = 0u32;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(session.interval()) => {
                match session.heartbeat(WorkerLoad::default()).await {
                    Ok(true) => {
                        if failures > 0 {
                            tracing::info!(worker_id, "heartbeat accepted again");
                            failures = 0;
                        }
                    }
                    Ok(false) => {
                        tracing::warn!(worker_id, "heartbeat rejected; re-registering");
                        failures += 1;
                        match WorkerSession::connect(&options).await {
                            Ok(reconnected) => {
                                session = reconnected;
                                failures = 0;
                            }
                            Err(err) => {
                                tracing::warn!(worker_id, %err, "re-registration failed; retrying");
                                backoff(&mut shutdown, failures).await;
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(worker_id, %err, "heartbeat transport failed; retrying");
                        failures += 1;
                        backoff(&mut shutdown, failures).await;
                    }
                }
            }
            _ = shutdown.changed() => {
                tracing::info!(worker_id, "worker shutting down");
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use wm_protocol::control::v1::control_service_server::ControlServiceServer;

    // The worker crate has no dependency on wm-controller; the test spins a
    // minimal in-crate ControlService server instead.
    mod wm_controller_shim {
        use std::sync::Mutex;
        use tonic::{Request, Response, Status};
        use wm_protocol::common::v1::{ErrorCode, OperationResult};
        use wm_protocol::control::v1::control_service_server::ControlService;
        use wm_protocol::control::v1::{
            HeartbeatRequest, HeartbeatResponse, RegisterWorkerRequest, RegisterWorkerResponse,
        };
        use wm_protocol::PROTOCOL_VERSION;

        #[derive(Default)]
        pub struct Registry {
            pub registered: Mutex<Vec<String>>,
            pub heartbeats: std::sync::atomic::AtomicUsize,
        }

        pub struct TestControl {
            pub registry: std::sync::Arc<Registry>,
        }

        fn ok(generation: u64) -> OperationResult {
            OperationResult {
                code: ErrorCode::Ok as i32,
                reason_code: "ok".into(),
                detail: String::new(),
                generation,
            }
        }

        #[tonic::async_trait]
        impl ControlService for TestControl {
            async fn register_worker(
                &self,
                request: Request<RegisterWorkerRequest>,
            ) -> Result<Response<RegisterWorkerResponse>, Status> {
                let req = request.into_inner();
                if req.protocol_version != PROTOCOL_VERSION {
                    return Ok(Response::new(RegisterWorkerResponse {
                        result: Some(OperationResult {
                            code: ErrorCode::Unsupported as i32,
                            reason_code: "protocol_version_mismatch".into(),
                            detail: String::new(),
                            generation: 0,
                        }),
                        generation: 0,
                        heartbeat_interval_ms: 0,
                    }));
                }
                self.registry
                    .registered
                    .lock()
                    .unwrap()
                    .push(req.worker_id.clone());
                Ok(Response::new(RegisterWorkerResponse {
                    result: Some(ok(1)),
                    generation: 1,
                    heartbeat_interval_ms: 50,
                }))
            }

            async fn heartbeat(
                &self,
                _request: Request<HeartbeatRequest>,
            ) -> Result<Response<HeartbeatResponse>, Status> {
                self.registry
                    .heartbeats
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Response::new(HeartbeatResponse {
                    result: Some(ok(1)),
                    accepted: true,
                }))
            }
        }
    }

    #[tokio::test]
    async fn worker_registers_and_runs_until_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let registry = std::sync::Arc::new(wm_controller_shim::Registry::default());

        let server = tonic::transport::Server::builder()
            .add_service(ControlServiceServer::new(wm_controller_shim::TestControl {
                registry: std::sync::Arc::clone(&registry),
            }))
            .serve_with_incoming(TcpListenerStream::new(listener));
        let server_handle = tokio::spawn(server);

        let options = WorkerOptions {
            controller_endpoint: format!("http://{addr}"),
            worker_id: "worker-test".into(),
            heartbeat_interval_ms: 50,
            ..WorkerOptions::default()
        };

        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(run(options, rx));
        tokio::time::sleep(Duration::from_millis(180)).await;
        tx.send(true).unwrap();
        handle.await.unwrap().unwrap();

        assert!(registry
            .registered
            .lock()
            .unwrap()
            .contains(&"worker-test".to_string()));
        assert!(
            registry
                .heartbeats
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0,
            "the heartbeat loop must actually reach the controller"
        );
        server_handle.abort();
    }

    #[tokio::test]
    async fn protocol_mismatch_refuses_to_start() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        struct Rejecting;
        use tonic::{Request, Response, Status};
        use wm_protocol::control::v1::RegisterWorkerResponse;

        #[tonic::async_trait]
        impl wm_protocol::control::v1::control_service_server::ControlService for Rejecting {
            async fn register_worker(
                &self,
                _request: Request<RegisterWorkerRequest>,
            ) -> Result<Response<RegisterWorkerResponse>, Status> {
                Ok(Response::new(RegisterWorkerResponse {
                    result: Some(wm_protocol::common::v1::OperationResult {
                        code: ErrorCode::Unsupported as i32,
                        reason_code: "protocol_version_mismatch".into(),
                        detail: "old controller".into(),
                        generation: 0,
                    }),
                    generation: 0,
                    heartbeat_interval_ms: 0,
                }))
            }

            async fn heartbeat(
                &self,
                _request: Request<HeartbeatRequest>,
            ) -> Result<Response<wm_protocol::control::v1::HeartbeatResponse>, Status> {
                unimplemented!()
            }
        }

        let server = tonic::transport::Server::builder()
            .add_service(ControlServiceServer::new(Rejecting))
            .serve_with_incoming(TcpListenerStream::new(listener));
        let server_handle = tokio::spawn(server);

        let options = WorkerOptions {
            controller_endpoint: format!("http://{addr}"),
            ..WorkerOptions::default()
        };
        let err = match WorkerSession::connect(&options).await {
            Err(e) => e,
            Ok(_) => panic!("expected registration refusal"),
        };
        assert!(err.to_string().contains("registration refused"));

        server_handle.abort();
    }
}
