//! In-memory controller registry state (Phase 1 minimal control plane).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A registered worker's control-plane view.
#[derive(Debug, Clone)]
pub struct WorkerEntry {
    pub worker_id: String,
    pub generation: u64,
    pub capabilities: Vec<String>,
    pub adapter_version: String,
    pub runtime_version: String,
    pub last_heartbeat: Instant,
    pub registered_at: Instant,
}

/// Lifecycle of a run record. Phase 1 records the run and its stop; plan
/// dispatch to backends lands with Phase 2 (WM-02xx).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Created,
    Stopped,
}

/// One run created through `POST /api/v1/runs`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunEntry {
    pub run_id: String,
    /// Swell the run belongs to; assigned by the controller when omitted.
    pub swell_id: String,
    /// Path of the validated spectrum config backing this run.
    pub spectrum_path: String,
    pub state: RunState,
    /// Seconds since the Unix epoch.
    pub created_at: u64,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Serializable form of one worker entry. `Instant` timestamps cannot
/// cross a restart; liveness is re-established by the next heartbeat.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PersistedWorker {
    pub worker_id: String,
    pub generation: u64,
    pub capabilities: Vec<String>,
    pub adapter_version: String,
    pub runtime_version: String,
}

/// Everything the production control plane mutates, persisted as one
/// file. Generations and run counters are preserved so ids never repeat
/// after a restart.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ControllerStateSnapshot {
    pub workers: Vec<PersistedWorker>,
    pub runs: Vec<RunEntry>,
    pub next_generation: u64,
    pub next_run: u64,
}

#[derive(Debug)]
pub struct ControllerState {
    inner: Mutex<HashMap<String, WorkerEntry>>,
    runs: Mutex<HashMap<String, RunEntry>>,
    heartbeat_interval: Duration,
    next_generation: Mutex<u64>,
    next_run: Mutex<u64>,
    snapshot_path: Option<PathBuf>,
}

impl ControllerState {
    pub fn new(heartbeat_interval_ms: u32) -> Self {
        Self::new_with_snapshot(heartbeat_interval_ms, None)
    }

    /// Production constructor: when `snapshot_path` is set, mutations
    /// atomically persist the state and startup restores it first.
    pub fn new_with_snapshot(heartbeat_interval_ms: u32, snapshot_path: Option<PathBuf>) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            heartbeat_interval: Duration::from_millis(u64::from(heartbeat_interval_ms)),
            next_generation: Mutex::new(0),
            next_run: Mutex::new(0),
            snapshot_path,
        }
    }

    /// Validate a persisted snapshot and adopt every record at once.
    /// Corrupt data is refused whole; a restart never guesses ids.
    pub fn restore(snapshot: ControllerStateSnapshot) -> Result<Self, String> {
        let mut workers = HashMap::new();
        let mut max_generation = 0u64;
        for worker in snapshot.workers {
            if worker.worker_id.is_empty() || worker.generation == 0 {
                return Err("snapshot contains an invalid worker record".into());
            }
            max_generation = max_generation.max(worker.generation);
            let now = Instant::now();
            workers.insert(
                worker.worker_id.clone(),
                WorkerEntry {
                    worker_id: worker.worker_id,
                    generation: worker.generation,
                    capabilities: worker.capabilities,
                    adapter_version: worker.adapter_version,
                    runtime_version: worker.runtime_version,
                    last_heartbeat: now,
                    registered_at: now,
                },
            );
        }
        let mut runs = HashMap::new();
        let mut max_run = 0u64;
        for run in snapshot.runs {
            if run.run_id.is_empty() {
                return Err("snapshot contains an invalid run record".into());
            }
            let n = run
                .run_id
                .strip_prefix("run-")
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(|| {
                    format!("snapshot run id {} is not controller-issued", run.run_id)
                })?;
            max_run = max_run.max(n);
            runs.insert(run.run_id.clone(), run);
        }
        if snapshot.next_generation < max_generation || snapshot.next_run < max_run {
            return Err("snapshot counters would reuse an existing id".into());
        }
        Ok(Self {
            inner: Mutex::new(workers),
            runs: Mutex::new(runs),
            heartbeat_interval: Duration::from_millis(5000),
            next_generation: Mutex::new(snapshot.next_generation),
            next_run: Mutex::new(snapshot.next_run),
            snapshot_path: None,
        })
    }

    /// Take a consistent snapshot of the authoritative state.
    pub fn snapshot(&self) -> ControllerStateSnapshot {
        let workers = self
            .inner
            .lock()
            .unwrap()
            .values()
            .map(|w| PersistedWorker {
                worker_id: w.worker_id.clone(),
                generation: w.generation,
                capabilities: w.capabilities.clone(),
                adapter_version: w.adapter_version.clone(),
                runtime_version: w.runtime_version.clone(),
            })
            .collect();
        let runs = self.runs.lock().unwrap().values().cloned().collect();
        ControllerStateSnapshot {
            workers,
            runs,
            next_generation: *self.next_generation.lock().unwrap(),
            next_run: *self.next_run.lock().unwrap(),
        }
    }

    /// Persist after a mutation. No-op for in-memory/test states.
    pub fn persist(&self) -> anyhow::Result<()> {
        let Some(path) = &self.snapshot_path else {
            return Ok(());
        };
        crate::persistence::save_state_snapshot(path, &self.snapshot())
            .map_err(|e| anyhow::anyhow!("controller snapshot save failed: {e}"))
    }

    pub fn with_heartbeat_interval(mut self, heartbeat_interval_ms: u32) -> Self {
        self.heartbeat_interval = Duration::from_millis(u64::from(heartbeat_interval_ms));
        self
    }

    pub fn with_snapshot_path(mut self, snapshot_path: Option<PathBuf>) -> Self {
        self.snapshot_path = snapshot_path;
        self
    }

    pub fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval
    }

    /// Register a worker; a re-registration bumps to a fresh generation
    /// (WM-0013 §3.2: duplicate registration keys are deduped by returning
    /// the authoritative entry, not an error).
    pub fn register(
        &self,
        entry_worker_id: &str,
        capabilities: Vec<String>,
        adapter_version: String,
        runtime_version: String,
    ) -> u64 {
        let mut g = self.next_generation.lock().unwrap();
        *g += 1;
        let generation = *g;
        self.inner.lock().unwrap().insert(
            entry_worker_id.to_string(),
            WorkerEntry {
                worker_id: entry_worker_id.to_string(),
                generation,
                capabilities,
                adapter_version,
                runtime_version,
                last_heartbeat: Instant::now(),
                registered_at: Instant::now(),
            },
        );
        generation
    }

    /// Record a heartbeat. Returns false when the worker is unknown or its
    /// generation is stale (WM-0013 §2.4: old generations never win).
    pub fn heartbeat(&self, worker_id: &str, generation: u64) -> bool {
        let mut map = self.inner.lock().unwrap();
        match map.get_mut(worker_id) {
            Some(entry) if entry.generation == generation => {
                entry.last_heartbeat = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// Workers whose lease (heartbeat interval) has expired.
    pub fn expired_workers(&self) -> Vec<String> {
        let deadline = self.heartbeat_interval * 2;
        let map = self.inner.lock().unwrap();
        map.values()
            .filter(|e| e.last_heartbeat.elapsed() > deadline)
            .map(|e| e.worker_id.clone())
            .collect()
    }

    pub fn workers(&self) -> Vec<WorkerEntry> {
        let map = self.inner.lock().unwrap();
        let mut v: Vec<WorkerEntry> = map.values().cloned().collect();
        v.sort_by(|a, b| a.worker_id.cmp(&b.worker_id));
        v
    }

    pub fn worker(&self, worker_id: &str) -> Option<WorkerEntry> {
        self.inner.lock().unwrap().get(worker_id).cloned()
    }

    pub fn remove(&self, worker_id: &str) -> bool {
        self.inner.lock().unwrap().remove(worker_id).is_some()
    }

    /// Create a run record (WM-0111 `wm run`). The controller assigns the
    /// run id and, when the caller does not pin one, the swell id.
    pub fn create_run(&self, swell_id: Option<String>, spectrum_path: String) -> RunEntry {
        let mut n = self.next_run.lock().unwrap();
        *n += 1;
        let run_id = format!("run-{n}");
        let swell_id = swell_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("swell-{n:04}"));
        let entry = RunEntry {
            run_id: run_id.clone(),
            swell_id,
            spectrum_path,
            state: RunState::Created,
            created_at: unix_now(),
        };
        self.runs.lock().unwrap().insert(run_id, entry.clone());
        entry
    }

    pub fn run(&self, run_id: &str) -> Option<RunEntry> {
        self.runs.lock().unwrap().get(run_id).cloned()
    }

    /// Runs ordered by creation id so `wm status` output is stable.
    pub fn runs(&self) -> Vec<RunEntry> {
        let mut v: Vec<RunEntry> = self.runs.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        v
    }

    /// Stop a run (WM-0111 `wm stop`). Idempotent: stopping an already
    /// stopped run succeeds and leaves it stopped. Returns `None` for an
    /// unknown run id so the API can answer 404.
    pub fn stop_run(&self, run_id: &str) -> Option<RunEntry> {
        let mut map = self.runs.lock().unwrap();
        let entry = map.get_mut(run_id)?;
        entry.state = RunState::Stopped;
        Some(entry.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_assigns_monotonic_generations() {
        let state = ControllerState::new(1000);
        let g1 = state.register("w1", vec![], "0.1".into(), "0.1".into());
        let g2 = state.register("w2", vec![], "0.1".into(), "0.1".into());
        assert_eq!(g1, 1);
        assert_eq!(g2, 2);
    }

    #[test]
    fn re_registration_bumps_generation() {
        let state = ControllerState::new(1000);
        let g1 = state.register("w1", vec![], "0.1".into(), "0.1".into());
        let g2 = state.register("w1", vec!["cap".into()], "0.2".into(), "0.1".into());
        assert!(g2 > g1);
        let entry = state.worker("w1").unwrap();
        assert_eq!(entry.generation, g2);
        assert_eq!(entry.capabilities, vec!["cap".to_string()]);
    }

    #[test]
    fn stale_generation_heartbeat_is_rejected() {
        let state = ControllerState::new(1000);
        let g1 = state.register("w1", vec![], "0.1".into(), "0.1".into());
        let g2 = state.register("w1", vec![], "0.1".into(), "0.1".into());
        assert!(!state.heartbeat("w1", g1), "old generation must not win");
        assert!(state.heartbeat("w1", g2));
        assert!(!state.heartbeat("unknown", 1));
    }

    #[test]
    fn future_generation_heartbeat_is_rejected() {
        let state = ControllerState::new(1000);
        let g1 = state.register("w1", vec![], "0.1".into(), "0.1".into());
        assert!(
            !state.heartbeat("w1", u64::MAX),
            "future generation must not be accepted"
        );
        // The accepted generation is still the genuine one: a future
        // beat must not freeze the worker out of the mesh.
        assert!(state.heartbeat("w1", g1));
    }

    #[test]
    fn snapshot_restore_preserves_ids_and_generations() {
        let state = ControllerState::new(1000);
        let generation = state.register("w1", vec!["native".into()], "0.1".into(), "0.2".into());
        let run = state.create_run(Some("swell-a".into()), "spectrum.yaml".into());
        let snapshot = state.snapshot();

        let restored = ControllerState::restore(snapshot)
            .unwrap()
            .with_heartbeat_interval(1000);
        assert_eq!(restored.worker("w1").unwrap().generation, generation);
        assert_eq!(restored.run(&run.run_id).unwrap().swell_id, "swell-a");
        // Counters advance past restored records: no id reuse.
        assert_eq!(
            restored.register("w2", vec![], String::new(), String::new()),
            generation + 1
        );
        assert_eq!(restored.create_run(None, String::new()).run_id, "run-2");
    }

    #[test]
    fn restore_refuses_counter_regression() {
        let state = ControllerState::new(1000);
        state.register("w1", vec![], String::new(), String::new());
        let mut snapshot = state.snapshot();
        snapshot.next_generation = 0;
        assert!(ControllerState::restore(snapshot).is_err());
    }

    #[test]
    fn remove_and_list_roundtrip() {
        let state = ControllerState::new(1000);
        state.register("a", vec![], String::new(), String::new());
        state.register("b", vec![], String::new(), String::new());
        assert_eq!(state.workers().len(), 2);
        assert_eq!(state.workers()[0].worker_id, "a");
        assert!(state.remove("a"));
        assert!(!state.remove("a"));
        assert_eq!(state.workers().len(), 1);
    }
}
