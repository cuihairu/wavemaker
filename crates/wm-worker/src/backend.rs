//! Native Backend service (WM-0106): capability handshake and the
//! plan/start/stop operations, driven by the wm-core Backend state machine
//! (WM-0109) and the `wavemaker.backend.v1` contract.
//!
//! Rules enforced here (docs/backends.md, docs/spec/protobuf-conventions.md):
//! - incompatible protocol versions are refused at handshake, never
//!   silently downgraded;
//! - ApplyPlan is idempotent by `plan_digest`; Start/Stop are idempotent by
//!   `operation_id`;
//! - every request carrying a stale generation is rejected
//!   (FAILED_PRECONDITION) — late events never overwrite newer state;
//! - illegal state transitions return FAILED_PRECONDITION with the state
//!   machine's reason code.

use std::sync::Mutex;

use tonic::{Request, Response, Status};
use wm_core::backend::{BackendState, BackendStateMachine, StateMachineError, TransitionRecord};
use wm_core::{Generation, SwellId};
use wm_protocol::backend::v1::backend_service_server::BackendService;
use wm_protocol::backend::v1::{
    ApplyPlanRequest, ApplyPlanResponse, HandshakeRequest, HandshakeResponse, StartRequest,
    StartResponse, StopRequest, StopResponse,
};
use wm_protocol::common::v1::{ErrorCode, OperationResult};
use wm_protocol::PROTOCOL_VERSION;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum OperationKind {
    Start,
    Stop,
}

/// Mutable backend core guarded by the service.
struct BackendCore {
    machine: BackendStateMachine,
    /// Digest of the currently accepted plan (idempotency key).
    plan_digest: Option<String>,
    /// (operation kind, operation_id) already completed. Start and stop
    /// share neither a state machine nor an id namespace: a controller
    /// retrying a start id must never be treated as a completed stop.
    completed_operations: std::collections::HashSet<(OperationKind, String)>,
}

/// Native execution backend service. Phase 1 advertises the `native`
/// capability; engine-bot capabilities arrive with Phase 2.
pub struct NativeBackendService {
    capabilities: Vec<String>,
    core: Mutex<BackendCore>,
}

fn result_ok(generation: Generation) -> OperationResult {
    OperationResult {
        code: ErrorCode::Ok as i32,
        reason_code: "ok".into(),
        detail: String::new(),
        generation: generation.0,
    }
}

fn result_failed_precondition(
    reason: &str,
    detail: String,
    generation: Generation,
) -> OperationResult {
    OperationResult {
        code: ErrorCode::FailedPrecondition as i32,
        reason_code: reason.into(),
        detail,
        generation: generation.0,
    }
}

fn result_unsupported(reason: &str, detail: String) -> OperationResult {
    OperationResult {
        code: ErrorCode::Unsupported as i32,
        reason_code: reason.into(),
        detail,
        generation: 0,
    }
}

fn state_error_to_result(err: &StateMachineError, generation: Generation) -> OperationResult {
    match err {
        StateMachineError::InvalidTransition { from, to } => result_failed_precondition(
            "invalid_state_transition",
            format!("backend in state {from:?} cannot transition to {to:?}"),
            generation,
        ),
        StateMachineError::StaleGeneration { got, current } => result_failed_precondition(
            "stale_generation",
            format!("request generation {got} is behind current {current}"),
            generation,
        ),
    }
}

impl NativeBackendService {
    /// Create a backend in the `Created` state with the given capabilities.
    pub fn new(capabilities: Vec<String>) -> Self {
        Self {
            core: Mutex::new(BackendCore {
                machine: BackendStateMachine::new("native-backend"),
                plan_digest: None,
                completed_operations: std::collections::HashSet::new(),
            }),
            capabilities,
        }
    }

    pub fn capabilities(&self) -> &[String] {
        &self.capabilities
    }

    /// Current machine state and generation (for tests and diagnostics).
    pub fn snapshot(&self) -> (BackendState, Generation) {
        let core = self.core.lock().unwrap();
        (core.machine.state(), core.machine.generation())
    }

    /// Recorded state changes (for tests and diagnostics).
    pub fn history(&self) -> Vec<TransitionRecord> {
        let core = self.core.lock().unwrap();
        core.machine.history().to_vec()
    }
}

#[tonic::async_trait]
impl BackendService for NativeBackendService {
    async fn handshake(
        &self,
        request: Request<HandshakeRequest>,
    ) -> Result<Response<HandshakeResponse>, Status> {
        let req = request.into_inner();

        if req.protocol_version != PROTOCOL_VERSION {
            return Ok(Response::new(HandshakeResponse {
                result: Some(result_unsupported(
                    "protocol_version_mismatch",
                    format!(
                        "backend speaks protocol v{PROTOCOL_VERSION}; controller offered v{}",
                        req.protocol_version
                    ),
                )),
                generation: 0,
                capabilities: Vec::new(),
            }));
        }

        let mut core = self.core.lock().unwrap();

        // Handshake walks Created/Degraded/Recovering → Handshaking → Ready.
        // Any other state (e.g. Stopped, PlanAccepted) has no legal path back
        // to Handshaking in the docs/backends.md table, so it is refused.
        if core.machine.state() != BackendState::Handshaking {
            let g = core.machine.generation();
            if let Err(e) = core.machine.transition(
                g,
                BackendState::Handshaking,
                "handshake_requested",
                &req.backend_id,
            ) {
                let g = core.machine.generation();
                return Ok(Response::new(HandshakeResponse {
                    result: Some(state_error_to_result(&e, g)),
                    generation: g.0,
                    capabilities: Vec::new(),
                }));
            }
        }

        let gen = core.machine.generation();
        let record = core.machine.transition(
            gen,
            BackendState::Ready,
            "handshake_completed",
            &req.backend_id,
        );
        let generation = match record {
            Ok(rec) => rec.generation,
            Err(e) => {
                let g = core.machine.generation();
                return Ok(Response::new(HandshakeResponse {
                    result: Some(state_error_to_result(&e, g)),
                    generation: g.0,
                    capabilities: Vec::new(),
                }));
            }
        };

        tracing::info!(
            backend_id = %req.backend_id,
            adapter_version = %req.adapter_version,
            engine_version = %req.engine_version,
            generation = generation.0,
            "backend handshake completed"
        );

        Ok(Response::new(HandshakeResponse {
            result: Some(result_ok(generation)),
            generation: generation.0,
            capabilities: self.capabilities.clone(),
        }))
    }

    async fn apply_plan(
        &self,
        request: Request<ApplyPlanRequest>,
    ) -> Result<Response<ApplyPlanResponse>, Status> {
        let req = request.into_inner();
        let mut core = self.core.lock().unwrap();

        // Late events must never overwrite newer state: a request stamped
        // with an older generation is refused before anything else.
        let current = core.machine.generation();
        if req.generation < current.0 {
            return Ok(Response::new(ApplyPlanResponse {
                result: Some(result_failed_precondition(
                    "stale_generation",
                    format!(
                        "request generation {} is behind current {current}",
                        req.generation
                    ),
                    current,
                )),
            }));
        }
        let generation = current;

        // Idempotent replay: a fully accepted plan is a no-op; a plan that
        // stopped after `Initialized` can resume at the next edge instead of
        // being permanently poisoned by the same digest.
        let same_digest = core.plan_digest.as_deref() == Some(req.plan_digest.as_str());
        if same_digest && core.machine.state() == BackendState::PlanAccepted {
            return Ok(Response::new(ApplyPlanResponse {
                result: Some(result_ok(generation)),
            }));
        }
        if same_digest && core.machine.state() == BackendState::Initialized {
            let g = core.machine.generation();
            if let Err(e) = core.machine.transition(
                g,
                BackendState::PlanAccepted,
                "plan_accepted",
                &req.plan_digest,
            ) {
                let g = core.machine.generation();
                return Ok(Response::new(ApplyPlanResponse {
                    result: Some(state_error_to_result(&e, g)),
                }));
            }
            return Ok(Response::new(ApplyPlanResponse {
                result: Some(result_ok(g)),
            }));
        }

        // Bind the swell only when the plan transitions are certain to run: a
        // refused request must leave the binding — and every later record —
        // attributed to the swell that actually owns the current state.
        if !core
            .machine
            .state()
            .can_transition_to(BackendState::Initialized)
        {
            let g = core.machine.generation();
            return Ok(Response::new(ApplyPlanResponse {
                result: Some(result_failed_precondition(
                    "invalid_state_transition",
                    format!(
                        "backend in state {:?} cannot accept a plan",
                        core.machine.state()
                    ),
                    g,
                )),
            }));
        }
        core.machine.bind_swell(SwellId(req.swell_id.clone()));

        // Ready -> Initialized -> PlanAccepted (docs/backends.md chain).
        for (to, reason) in [
            (BackendState::Initialized, "backend_initialized"),
            (BackendState::PlanAccepted, "plan_accepted"),
        ] {
            if let Err(e) = core
                .machine
                .transition(generation, to, reason, &req.plan_digest)
            {
                let g = core.machine.generation();
                return Ok(Response::new(ApplyPlanResponse {
                    result: Some(state_error_to_result(&e, g)),
                }));
            }
            // Record the digest after each edge so a partial application can
            // be resumed by an identical retry rather than rejected forever.
            core.plan_digest = Some(req.plan_digest.clone());
        }

        core.plan_digest = Some(req.plan_digest);
        tracing::info!(
            swell_id = %req.swell_id,
            generation = generation.0,
            "plan applied"
        );

        Ok(Response::new(ApplyPlanResponse {
            result: Some(result_ok(generation)),
        }))
    }

    async fn start(
        &self,
        request: Request<StartRequest>,
    ) -> Result<Response<StartResponse>, Status> {
        let req = request.into_inner();
        let mut core = self.core.lock().unwrap();

        let current = core.machine.generation();
        if req.generation < current.0 {
            return Ok(Response::new(StartResponse {
                result: Some(result_failed_precondition(
                    "stale_generation",
                    format!(
                        "request generation {} is behind current {current}",
                        req.generation
                    ),
                    current,
                )),
            }));
        }
        let generation = current;

        // Idempotent replay of a completed start.
        if core
            .completed_operations
            .contains(&(OperationKind::Start, req.operation_id.clone()))
        {
            let g = core.machine.generation();
            return Ok(Response::new(StartResponse {
                result: Some(result_ok(g)),
            }));
        }

        if let Err(e) = core.machine.transition(
            generation,
            BackendState::Running,
            "start_requested",
            &req.operation_id,
        ) {
            let g = core.machine.generation();
            return Ok(Response::new(StartResponse {
                result: Some(state_error_to_result(&e, g)),
            }));
        }

        core.completed_operations
            .insert((OperationKind::Start, req.operation_id.clone()));
        tracing::info!(swell_id = %req.swell_id, operation_id = %req.operation_id, "backend started");

        let g = core.machine.generation();
        Ok(Response::new(StartResponse {
            result: Some(result_ok(g)),
        }))
    }

    async fn stop(&self, request: Request<StopRequest>) -> Result<Response<StopResponse>, Status> {
        let req = request.into_inner();
        let mut core = self.core.lock().unwrap();

        let current = core.machine.generation();
        if req.generation < current.0 {
            return Ok(Response::new(StopResponse {
                result: Some(result_failed_precondition(
                    "stale_generation",
                    format!(
                        "request generation {} is behind current {current}",
                        req.generation
                    ),
                    current,
                )),
            }));
        }
        let generation = current;

        // Idempotent replay of a completed stop.
        if core
            .completed_operations
            .contains(&(OperationKind::Stop, req.operation_id.clone()))
        {
            let g = core.machine.generation();
            return Ok(Response::new(StopResponse {
                result: Some(result_ok(g)),
            }));
        }

        // Running/AdmissionStopped -> Draining -> Stopped.
        let steps: &[(BackendState, &str)] = match core.machine.state() {
            BackendState::Running => &[
                (BackendState::AdmissionStopped, "stop_requested"),
                (BackendState::Draining, "draining"),
            ],
            BackendState::AdmissionStopped => &[(BackendState::Draining, "draining")],
            BackendState::Draining => &[],
            _ => {
                let g = core.machine.generation();
                return Ok(Response::new(StopResponse {
                    result: Some(result_failed_precondition(
                        "invalid_state_transition",
                        format!(
                            "backend in state {:?} cannot be stopped",
                            core.machine.state()
                        ),
                        g,
                    )),
                }));
            }
        };

        for (to, reason) in steps {
            if let Err(e) = core
                .machine
                .transition(generation, *to, *reason, &req.operation_id)
            {
                let g = core.machine.generation();
                return Ok(Response::new(StopResponse {
                    result: Some(state_error_to_result(&e, g)),
                }));
            }
        }
        if let Err(e) = core.machine.transition(
            generation,
            BackendState::Stopped,
            "stopped",
            &req.operation_id,
        ) {
            let g = core.machine.generation();
            return Ok(Response::new(StopResponse {
                result: Some(state_error_to_result(&e, g)),
            }));
        }

        core.completed_operations
            .insert((OperationKind::Stop, req.operation_id.clone()));
        tracing::info!(
            swell_id = %req.swell_id,
            operation_id = %req.operation_id,
            grace_period_ms = req.grace_period_ms,
            "backend stopped"
        );

        let g = core.machine.generation();
        Ok(Response::new(StopResponse {
            result: Some(result_ok(g)),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_starts_in_created_with_capabilities() {
        let svc = NativeBackendService::new(vec!["native".into()]);
        let (state, gen) = svc.snapshot();
        assert_eq!(state, BackendState::Created);
        assert_eq!(gen, Generation::INITIAL);
        assert_eq!(svc.capabilities(), ["native"]);
    }

    #[test]
    fn ok_results_carry_generation() {
        let r = result_ok(Generation(7));
        assert_eq!(r.code(), ErrorCode::Ok);
        assert_eq!(r.generation, 7);
    }

    /// Native Backend conformance (WM-0321): a plan application binds the
    /// swell, so every state change from then on carries it (docs/backends.md).
    #[tokio::test]
    async fn apply_plan_binds_swell_and_records_it() {
        let svc = NativeBackendService::new(vec!["native".into()]);
        svc.handshake(Request::new(HandshakeRequest {
            protocol_version: wm_protocol::PROTOCOL_VERSION,
            backend_id: "backend-1".into(),
            adapter_version: "0.1".into(),
            engine_version: "native".into(),
        }))
        .await
        .unwrap();

        let resp = svc
            .apply_plan(Request::new(ApplyPlanRequest {
                swell_id: "swell-9".into(),
                generation: 1,
                plan_digest: "sha256:plan-a".into(),
                plan_payload: vec![],
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.result.unwrap().code(), ErrorCode::Ok);

        let hist = svc.history();
        // Handshake records predate the binding → empty swell.
        assert!(hist
            .iter()
            .filter(|r| r.to == BackendState::Ready)
            .all(|r| r.swell_id == SwellId(String::new())));
        // Plan records postdate the binding → swell-9.
        for rec in hist
            .iter()
            .filter(|r| r.to == BackendState::Initialized || r.to == BackendState::PlanAccepted)
        {
            assert_eq!(rec.swell_id, SwellId("swell-9".into()));
        }
        // The bound swell is visible on the machine.
        assert_eq!(svc.snapshot().0, BackendState::PlanAccepted);
    }

    #[tokio::test]
    async fn apply_plan_resumes_after_a_partial_application() {
        let svc = NativeBackendService::new(vec!["native".into()]);
        svc.handshake(Request::new(HandshakeRequest {
            protocol_version: wm_protocol::PROTOCOL_VERSION,
            backend_id: "backend-1".into(),
            adapter_version: "0.1".into(),
            engine_version: "native".into(),
        }))
        .await
        .unwrap();

        {
            let mut core = svc.core.lock().unwrap();
            core.machine.bind_swell(SwellId("swell-resume".into()));
            let g = core.machine.generation();
            core.machine
                .transition(
                    g,
                    BackendState::Initialized,
                    "backend_initialized",
                    "sha256:plan-resume",
                )
                .unwrap();
            core.plan_digest = Some("sha256:plan-resume".into());
        }

        let generation = svc.snapshot().1;
        let resp = svc
            .apply_plan(Request::new(ApplyPlanRequest {
                swell_id: "swell-resume".into(),
                generation: generation.0,
                plan_digest: "sha256:plan-resume".into(),
                plan_payload: vec![],
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.result.unwrap().code(), ErrorCode::Ok);
        assert_eq!(svc.snapshot().0, BackendState::PlanAccepted);
    }

    /// A rejected ApplyPlan must not touch the swell binding: the request
    /// below fails the state check (PlanAccepted has no edge back to
    /// Initialized), so the machine stays bound to swell-a and every later
    /// record attributes to it — not to the swell whose plan was refused.
    #[tokio::test]
    async fn rejected_apply_plan_does_not_overwrite_swell_binding() {
        let svc = NativeBackendService::new(vec!["native".into()]);
        svc.handshake(Request::new(HandshakeRequest {
            protocol_version: wm_protocol::PROTOCOL_VERSION,
            backend_id: "backend-1".into(),
            adapter_version: "0.1".into(),
            engine_version: "native".into(),
        }))
        .await
        .unwrap();

        for (swell, digest) in [("swell-a", "sha256:plan-a"), ("swell-b", "sha256:plan-b")] {
            let resp = svc
                .apply_plan(Request::new(ApplyPlanRequest {
                    swell_id: swell.into(),
                    generation: 1,
                    plan_digest: digest.into(),
                    plan_payload: vec![],
                }))
                .await
                .unwrap()
                .into_inner();
            if swell == "swell-a" {
                assert_eq!(resp.result.unwrap().code(), ErrorCode::Ok);
            } else {
                assert_eq!(
                    resp.result.unwrap().code(),
                    ErrorCode::FailedPrecondition,
                    "second plan is refused: backend already PlanAccepted"
                );
            }
        }

        // The subsequent start must attribute to swell-a, the swell whose
        // plan was actually accepted.
        let resp = svc
            .start(Request::new(StartRequest {
                swell_id: "swell-a".into(),
                generation: 2,
                operation_id: "op-1".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.result.unwrap().code(), ErrorCode::Ok);

        let running = svc
            .history()
            .into_iter()
            .find(|r| r.to == BackendState::Running)
            .expect("start records a Running transition");
        assert_eq!(
            running.swell_id,
            SwellId("swell-a".into()),
            "refused plan must not steal the binding"
        );
    }

    #[tokio::test]
    async fn start_and_stop_have_separate_idempotency_namespaces() {
        let svc = NativeBackendService::new(vec!["native".into()]);
        svc.handshake(Request::new(HandshakeRequest {
            protocol_version: wm_protocol::PROTOCOL_VERSION,
            backend_id: "backend-1".into(),
            adapter_version: "0.1".into(),
            engine_version: "native".into(),
        }))
        .await
        .unwrap();
        svc.apply_plan(Request::new(ApplyPlanRequest {
            swell_id: "swell-1".into(),
            generation: 1,
            plan_digest: "sha256:plan-a".into(),
            plan_payload: vec![],
        }))
        .await
        .unwrap();
        let generation = svc.snapshot().1 .0;
        let operation_id = "shared-op-id";
        let started = svc
            .start(Request::new(StartRequest {
                swell_id: "swell-1".into(),
                generation,
                operation_id: operation_id.into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(started.result.unwrap().code(), ErrorCode::Ok);
        assert_eq!(svc.snapshot().0, BackendState::Running);

        // Reusing the START id for STOP must execute the stop, not be
        // swallowed as an idempotent replay.
        let stopped = svc
            .stop(Request::new(StopRequest {
                swell_id: "swell-1".into(),
                generation,
                operation_id: operation_id.into(),
                grace_period_ms: 0,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(stopped.result.unwrap().code(), ErrorCode::Ok);
        assert_eq!(svc.snapshot().0, BackendState::Stopped);
    }
}
