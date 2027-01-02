//! Native `mib-memory-backend/0.2` Track A adapter driving real `anda_brain` +
//! `anda_cognitive_nexus` inside isolated `Experiment` Spaces.
//!
//! Kept strictly outside the production `anda_brain` HTTP service router (see
//! `anda_brain_mib_backend` binary): every `run_id` owns an isolated `InMemory`
//! `Experiment` with its own manual `BusinessClock`, zero shared state across
//! runs, and zero reference-oracle calls.
//!
//! Supported `mib-memory-backend/0.2` capabilities:
//! - Core lifecycle: `describe`, `reset`, `observe`, `retrieve`, `maintain`,
//!   `session_boundary`, `close` with cumulative `StageCost` receipts.
//! - `token_budget`: exact `o200k_base` (`tiktoken-rs`) + character budget
//!   clipping over discrete belief-projected `MemoryItem`s.
//! - `attention`: zero-business-LLM prospective prefilter over open `Commitment`
//!   records in `anda_cognitive_nexus` (ISO `virtual_time` deadlines +
//!   event/conjunction triggers). `Watch` records are not evaluated here.
//! - `expand`: deterministic, zero-model graph neighborhood and `basis_ref`
//!   evidence expansion over `anda_cognitive_nexus`.
//! - `persisted_state`: cross-session export/restore via real KIP 2.0
//!   `KIP-Cognitive-Capsule` artifacts (`EXPORT CAPSULE` + `import_capsule`).
//! - `artifact_introspection`: 2x2 Transfer Diagnostics (`AO` cell) via
//!   `export_artifacts` and `inject_artifacts` over `Skill`, `SkillRevision`,
//!   `Experience`, `Insight`, and `Commitment` elements in `anda_cognitive_nexus`.

use crate::{
    PROFILE,
    agents::{
        SELF_USER_ID,
        prompts::{PromptTarget, active_prompt, mode_reference},
    },
    experiments::{CostStage, CostSummary, Experiment, ExperimentIdentity, MemoryMode},
    kip,
    recall_budget::{self, RecallBudget},
    space::{AppState, ProcessingState},
    types::{FormationInput, InputContext, MaintenanceScope},
};
use anda_cognitive_nexus::capsule::{SymbolMapping, payload_digest};
use anda_core::{BoxError, Message};
use anda_kip::{
    Capsule, CapsuleIntegrity, CapsuleKind, CapsuleManifest, CapsulePayload, CapsuleRecords,
    CapsuleSource, DRAFT_PACKAGE_REF, Request as KipRequest,
    memory::binding::{
        self as wire, Budget as WireBudget, Operation as WireOp, RecallDetail,
        RecallInput as WireRecallInput, RecallMode, RecallTime, Request as WireRequest,
    },
};
use axum::{
    Json as AxumJson, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response as HttpResponse},
    routing::{get, post},
};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, OnceCell},
};

pub const PROTOCOL_V2: &str = "mib-memory-backend/0.2";
pub const MIB_ENVELOPE_V2: &str = "0.2";
pub const HTTP_PREFIX_V2: &str = "/mib-memory/v0.2";

const MAX_HOST_REQUESTS: usize = 200_000;
const MAX_RUN_REQUESTS: usize = 25_000;
const MAX_ID_BYTES: usize = 256;
const DEFAULT_LIMIT_CHARS: usize = 32_768;
const MAX_LIMIT_CHARS: u64 = 1_000_000;
const DRAFT_HANDLING_KEY: &str = "anda_brain/draft_definitions";

#[derive(Clone, Debug)]
pub struct MibBackendConfig {
    pub identity: ExperimentIdentity,
    pub timeout: Duration,
    pub idle: Duration,
    pub max_active_runs: usize,
    pub max_runs: usize,
    pub batch_size: usize,
    pub space_tier: u32,
    pub recall_budget: Option<RecallBudget>,
}

impl Default for MibBackendConfig {
    fn default() -> Self {
        Self {
            identity: ExperimentIdentity {
                model_digest: sha256_hex(b"anda-brain:default-model"),
                tools_digest: sha256_hex(b"anda-brain:kip-2.0-nexus"),
                budget_digest: sha256_hex(b"anda-brain:o200k_base"),
            },
            timeout: Duration::from_secs(180),
            idle: Duration::from_secs(1800),
            max_active_runs: 64,
            max_runs: 2048,
            batch_size: 8,
            space_tier: 3,
            recall_budget: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WireEnvelopeRequest {
    #[serde(default)]
    pub mib: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    pub operation: String,
    #[serde(default)]
    pub virtual_time: Option<String>,
    #[serde(default = "empty_object")]
    pub body: Value,
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MibObservation {
    pub observation_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub virtual_time: Option<String>,
    #[serde(default)]
    pub actor: Option<Value>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub payload: Option<Value>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
}

#[derive(Clone, Debug)]
struct PendingObs {
    formatted: String,
    role: &'static str,
    counterparty: Option<String>,
    timestamp_iso: Option<String>,
}

#[derive(Default)]
struct RunState {
    requests: usize,
    business_time_ms: u64,
    seen_observations: BTreeMap<String, String>,
    pending: Vec<PendingObs>,
    has_open_commitments: bool,
    fired_commitments: BTreeSet<String>,
    /// Maps returned retrieve item IDs (`basis-...` or `C-...` / `P-...`) to
    /// underlying Nexus element IDs when known for multi-hop `expand`.
    expand_pins: HashMap<String, Vec<String>>,
}

struct ActiveRun {
    brain: Arc<Experiment>,
    state: Mutex<RunState>,
    touched_ms: AtomicU64,
    closed: AtomicBool,
    cached_costs: std::sync::Mutex<Option<CostSummary>>,
}

impl ActiveRun {
    async fn refresh_costs(&self) {
        if let Ok(summary) = self.brain.cost_summary().await {
            *self.cached_costs.lock().unwrap() = Some(summary);
        }
    }

    fn costs_json(&self) -> Value {
        let summary = self
            .cached_costs
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| CostSummary {
                receipts: vec![],
                unreported_stages: vec![
                    CostStage::Formation,
                    CostStage::Maintenance,
                    CostStage::Recall,
                ],
                accounting_complete: false,
            });
        // Backend owns Formation, Maintenance and Recall; BusinessModel/Tools/Observer
        // belong to MIB's evaluator-owned SameModelAgent.
        let unreported: Vec<&'static str> = summary
            .unreported_stages
            .iter()
            .filter_map(|stage| match stage {
                CostStage::Formation => Some("formation"),
                CostStage::Maintenance => Some("maintenance"),
                CostStage::Recall => Some("recall"),
                _ => None,
            })
            .collect();
        json!({
            "receipts": summary.receipts,
            "unreported_stages": unreported,
            "accounting_complete": false,
        })
    }
}

type IdemKey = (String, String, String);

struct IdemEntry {
    request_digest: String,
    outcome: OnceCell<(u16, Value, Option<Arc<ActiveRun>>)>,
}

pub struct MibMemoryBackendHost {
    app: AppState,
    config: MibBackendConfig,
    prompts_digest: String,
    runs: Mutex<HashMap<String, Arc<ActiveRun>>>,
    requests: std::sync::Mutex<HashMap<IdemKey, Arc<IdemEntry>>>,
}

impl MibMemoryBackendHost {
    pub fn new(app: AppState, config: MibBackendConfig) -> Arc<Self> {
        let prompts_digest = compute_prompts_digest();
        Arc::new(Self {
            app,
            config,
            prompts_digest,
            runs: Mutex::new(HashMap::new()),
            requests: std::sync::Mutex::new(HashMap::new()),
        })
    }

    pub fn descriptor(&self) -> Value {
        json!({
            "protocol": PROTOCOL_V2,
            "implementation": {
                "name": "anda-brain",
                "version": env!("CARGO_PKG_VERSION"),
                "vendor": "ldclabs",
            },
            "capabilities": {
                "observe": true,
                "retrieve": true,
                "maintenance": true,
                "session_boundary": true,
                "virtual_time": true,
                "run_isolation": true,
                "attention": true,
                "expand": true,
                "persisted_state": true,
                "token_budget": true,
                "artifact_introspection": true,
            },
            "identity": {
                "engine": "anda_cognitive_nexus",
                "kip_version": "2.0-draft",
                "model_digest": self.config.identity.model_digest,
                "tools_digest": self.config.identity.tools_digest,
                "budget_digest": self.config.identity.budget_digest,
                "prompts_digest": self.prompts_digest,
                "tokenizer": recall_budget::TOKENIZER,
                "batch_size": self.config.batch_size,
            },
        })
    }

    pub async fn dispatch(
        self: &Arc<Self>,
        req: WireEnvelopeRequest,
        expected_op: Option<&str>,
    ) -> (u16, Value) {
        if let Some(expected) = expected_op
            && req.operation != expected
        {
            return self.error_reply(&req, 400, "invalid_request", "route and operation mismatch");
        }
        if !req.body.is_object() {
            return self.error_reply(
                &req,
                400,
                "invalid_request",
                "request body must be a JSON object",
            );
        }
        if req.operation == "describe" {
            if let Some(proto) = req.protocol.as_deref()
                && proto != PROTOCOL_V2
            {
                return self.error_reply(
                    &req,
                    400,
                    "protocol_mismatch",
                    format!("unsupported protocol {proto:?}; expected {PROTOCOL_V2}"),
                );
            }
            if let Some(mib) = req.mib.as_deref()
                && mib != MIB_ENVELOPE_V2
            {
                return self.error_reply(
                    &req,
                    400,
                    "protocol_mismatch",
                    format!("unsupported mib envelope {mib:?}; expected {MIB_ENVELOPE_V2}"),
                );
            }
            return (
                200,
                json!({
                    "mib": MIB_ENVELOPE_V2,
                    "protocol": PROTOCOL_V2,
                    "run_id": req.run_id,
                    "request_id": req.request_id,
                    "status": "ok",
                    "body": self.descriptor(),
                }),
            );
        }

        if req.protocol.as_deref() != Some(PROTOCOL_V2)
            || req.mib.as_deref() != Some(MIB_ENVELOPE_V2)
        {
            return self.error_reply(
                &req,
                400,
                "protocol_mismatch",
                "mib-memory-backend/0.2 requires mib='0.2' and protocol='mib-memory-backend/0.2'",
            );
        }
        let Some(run_id) = req
            .run_id
            .as_deref()
            .filter(|s| (1..=MAX_ID_BYTES).contains(&s.len()))
            .map(str::to_string)
        else {
            return self.error_reply(&req, 400, "invalid_request", "missing or invalid run_id");
        };
        let Some(request_id) = req
            .request_id
            .as_deref()
            .filter(|s| (1..=MAX_ID_BYTES).contains(&s.len()))
            .map(str::to_string)
        else {
            return self.error_reply(
                &req,
                400,
                "invalid_request",
                "missing or invalid request_id",
            );
        };

        let req_digest = digest_json(&json!({
            "operation": &req.operation,
            "virtual_time": &req.virtual_time,
            "body": &req.body,
        }));
        let entry = {
            let mut map = self.requests.lock().unwrap();
            let full = map.len() >= MAX_HOST_REQUESTS;
            match map.entry((run_id.clone(), req.operation.clone(), request_id)) {
                Entry::Occupied(existing) => {
                    if existing.get().request_digest != req_digest {
                        return self.error_reply(
                            &req,
                            400,
                            "idempotency_conflict",
                            "request_id reused with different operation or payload",
                        );
                    }
                    existing.get().clone()
                }
                Entry::Vacant(_) if full && req.operation != "close" => {
                    return self.error_reply(&req, 503, "capacity_exceeded", "request cache full");
                }
                Entry::Vacant(slot) => slot
                    .insert(Arc::new(IdemEntry {
                        request_digest: req_digest,
                        outcome: OnceCell::new(),
                    }))
                    .clone(),
            }
        };

        let host = self.clone();
        let req_clone = req.clone();
        let (code, mut response, run_opt) = entry
            .outcome
            .get_or_init(|| async move {
                match std::panic::AssertUnwindSafe(Box::pin(
                    host.clone().execute_request(&run_id, &req_clone),
                ))
                .catch_unwind()
                .await
                {
                    Ok(res) => res,
                    Err(_) => {
                        let (_, err_env) = host.error_reply(
                            &req_clone,
                            500,
                            "execution_failure",
                            "backend operation panicked",
                        );
                        (500, err_env, None)
                    }
                }
            })
            .await
            .clone();

        if let Some(run) = run_opt {
            let costs = run.costs_json();
            if response["status"] == "ok" {
                response["body"]["cost_scope"] = json!("cumulative_run");
                response["body"]["costs"] = costs;
                if matches!(req.operation.as_str(), "retrieve" | "expand") {
                    response["body"]["accounting_complete"] = json!(false);
                }
            } else {
                response["extensions"] = json!({
                    "cost_scope": "cumulative_run",
                    "costs": costs,
                });
            }
        }
        (code, response)
    }

    async fn execute_request(
        self: Arc<Self>,
        run_id: &str,
        req: &WireEnvelopeRequest,
    ) -> (u16, Value, Option<Arc<ActiveRun>>) {
        self.reap_idle().await;
        if req.operation == "close" {
            let removed = self.runs.lock().await.remove(run_id);
            if let Some(run) = removed {
                run.refresh_costs().await;
                let _ = run.brain.close().await;
                run.closed.store(true, Ordering::SeqCst);
                let ok = self.ok_reply(req, json!({ "accepted": true, "closed": true }));
                return (200, ok, Some(run));
            }
            let empty_costs = json!({
                "receipts": [],
                "unreported_stages": ["formation", "maintenance", "recall"],
                "accounting_complete": false,
            });
            let ok = self.ok_reply(
                req,
                json!({
                    "accepted": true,
                    "closed": true,
                    "cost_scope": "cumulative_run",
                    "costs": empty_costs,
                }),
            );
            return (200, ok, None);
        }

        let run = match self.resolve_or_create_run(run_id, req).await {
            Ok(run) => run,
            Err((code, err_env)) => return (code, err_env, None),
        };
        run.touched_ms
            .store(anda_engine::unix_ms(), Ordering::SeqCst);

        let mut state = run.state.lock().await;
        if run.closed.load(Ordering::SeqCst) {
            let (code, err_env) = self.error_reply(req, 400, "invalid_state", "run is closed");
            return (code, err_env, Some(run.clone()));
        }
        if req.operation == "reset" && state.requests > 0 {
            let (code, err_env) = self.error_reply(
                req,
                400,
                "duplicate_run_id",
                "run_id has already been reset",
            );
            return (code, err_env, Some(run.clone()));
        }
        if state.requests >= MAX_RUN_REQUESTS {
            let (code, err_env) =
                self.error_reply(req, 503, "capacity_exceeded", "run request limit reached");
            return (code, err_env, Some(run.clone()));
        }

        let op_res =
            tokio::time::timeout(self.config.timeout, self.operate(&run, &mut state, req)).await;
        run.refresh_costs().await;
        state.requests += 1;
        drop(state);
        run.touched_ms
            .store(anda_engine::unix_ms(), Ordering::SeqCst);

        match op_res {
            Ok(Ok(body)) => (200, self.ok_reply(req, body), Some(run)),
            Ok(Err((code, err_code, msg))) => {
                let (_, err_env) = self.error_reply(req, code, err_code, msg);
                (code, err_env, Some(run))
            }
            Err(_) => {
                let _ = run.brain.close().await;
                run.closed.store(true, Ordering::SeqCst);
                let (_, err_env) =
                    self.error_reply(req, 504, "timeout", "backend operation timed out");
                (504, err_env, Some(run))
            }
        }
    }

    async fn resolve_or_create_run(
        &self,
        run_id: &str,
        req: &WireEnvelopeRequest,
    ) -> Result<Arc<ActiveRun>, (u16, Value)> {
        let mut runs = self.runs.lock().await;
        if let Some(existing) = runs.get(run_id) {
            return Ok(existing.clone());
        }
        if req.operation != "reset" {
            return Err(self.error_reply(
                req,
                400,
                "unknown_run_id",
                format!("unknown run_id: {run_id}"),
            ));
        }
        if let Some(mode) = req.body.get("mode").and_then(Value::as_str)
            && mode != "fresh"
        {
            return Err(self.error_reply(
                req,
                400,
                "invalid_request",
                "reset mode must be 'fresh'",
            ));
        }
        let active_count = runs
            .values()
            .filter(|r| !r.closed.load(Ordering::SeqCst))
            .count();
        if runs.len() >= self.config.max_runs || active_count >= self.config.max_active_runs {
            return Err(self.error_reply(
                req,
                503,
                "capacity_exceeded",
                "max_active_runs reached; close finished runs",
            ));
        }
        let vtime_raw = req
            .body
            .get("virtual_time")
            .and_then(Value::as_str)
            .or(req.virtual_time.as_deref());
        let now_ms = parse_optional_time_ms(vtime_raw)
            .map_err(|e| self.error_reply(req, 400, "invalid_request", e))?;

        let created = match &self.config.recall_budget {
            Some(budget) => {
                Experiment::create_with_recall_budget(
                    &self.app,
                    MemoryMode::Persistent,
                    self.config.identity.clone(),
                    now_ms,
                    budget.clone(),
                )
                .await
            }
            None => {
                Experiment::create(
                    &self.app,
                    MemoryMode::Persistent,
                    self.config.identity.clone(),
                    now_ms,
                )
                .await
            }
        }
        .map_err(|e| self.error_reply(req, 500, "backend_error", e))?;

        if self.config.space_tier > 1 {
            created
                .set_tier(self.config.space_tier)
                .await
                .map_err(|e| self.error_reply(req, 500, "backend_error", e))?;
        }

        let run = Arc::new(ActiveRun {
            brain: Arc::new(created),
            state: Mutex::new(RunState {
                business_time_ms: now_ms,
                ..Default::default()
            }),
            touched_ms: AtomicU64::new(anda_engine::unix_ms()),
            closed: AtomicBool::new(false),
            cached_costs: std::sync::Mutex::new(None),
        });
        runs.insert(run_id.to_string(), run.clone());
        Ok(run)
    }

    async fn operate(
        &self,
        run: &ActiveRun,
        state: &mut RunState,
        req: &WireEnvelopeRequest,
    ) -> Result<Value, (u16, &'static str, String)> {
        if let Some(vt) = req.virtual_time.as_deref() {
            let ms = parse_optional_time_ms(Some(vt))
                .map_err(|e| (400, "invalid_request", e.to_string()))?;
            if ms > state.business_time_ms {
                run.brain
                    .advance_to(ms)
                    .await
                    .map_err(|e| (400, "invalid_request", e.to_string()))?;
                state.business_time_ms = ms;
            }
        }

        match req.operation.as_str() {
            "reset" => Ok(json!({ "accepted": true })),

            "observe" => {
                let raw_obs = req
                    .body
                    .get("observation")
                    .ok_or_else(|| (400, "invalid_request", "missing body.observation".into()))?;
                let obs = MibObservation::deserialize(raw_obs)
                    .map_err(|e| (400, "invalid_request", format!("invalid observation: {e}")))?;
                if obs.observation_id.trim().is_empty() || obs.kind.trim().is_empty() {
                    return Err((
                        400,
                        "invalid_request",
                        "observation_id and type must be non-empty".into(),
                    ));
                }
                if let Some(vt) = obs.virtual_time.as_deref() {
                    let ms = parse_optional_time_ms(Some(vt))
                        .map_err(|e| (400, "invalid_request", e.to_string()))?;
                    if ms > state.business_time_ms {
                        run.brain
                            .advance_to(ms)
                            .await
                            .map_err(|e| (400, "invalid_request", e.to_string()))?;
                        state.business_time_ms = ms;
                    }
                }
                let obs_digest = digest_json(&obs);
                if let Some(prev) = state.seen_observations.get(&obs.observation_id) {
                    if prev != &obs_digest {
                        return Err((
                            400,
                            "idempotency_conflict",
                            "observation_id reused with different content".into(),
                        ));
                    }
                    let cands = self
                        .evaluate_attention(run, state, Some(&obs))
                        .await
                        .map_err(|e| (500, "backend_error", e.to_string()))?;
                    return Ok(json!({
                        "accepted": true,
                        "attention_candidates": cands,
                    }));
                }

                let immediate = should_flush_immediately(&obs, state.has_open_commitments);
                let pending_item = build_pending_obs(&obs, state.business_time_ms);
                state.pending.push(pending_item);
                state
                    .seen_observations
                    .insert(obs.observation_id.clone(), obs_digest);

                let pending_chars: usize = state.pending.iter().map(|p| p.formatted.len()).sum();
                if immediate
                    || state.pending.len() >= self.config.batch_size.max(1)
                    || pending_chars >= 5500
                {
                    self.flush_pending(run, state)
                        .await
                        .map_err(|e| (500, "backend_error", e.to_string()))?;
                }

                let candidates = if immediate {
                    self.evaluate_attention(run, state, Some(&obs))
                        .await
                        .map_err(|e| (500, "backend_error", e.to_string()))?
                } else {
                    vec![]
                };
                Ok(json!({
                    "accepted": true,
                    "attention_candidates": candidates,
                }))
            }

            "attention" => {
                if let Some(vt) = req.body.get("virtual_time").and_then(Value::as_str) {
                    let ms = parse_optional_time_ms(Some(vt))
                        .map_err(|e| (400, "invalid_request", e.to_string()))?;
                    if ms > state.business_time_ms {
                        run.brain
                            .advance_to(ms)
                            .await
                            .map_err(|e| (400, "invalid_request", e.to_string()))?;
                        state.business_time_ms = ms;
                    }
                }
                self.flush_pending(run, state)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                let obs = match req.body.get("observation").filter(|v| !v.is_null()) {
                    Some(v) => Some(MibObservation::deserialize(v).map_err(|e| {
                        (400, "invalid_request", format!("invalid observation: {e}"))
                    })?),
                    None => None,
                };
                let candidates = self
                    .evaluate_attention(run, state, obs.as_ref())
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                Ok(json!({ "candidates": candidates }))
            }

            "retrieve" => {
                let query = req
                    .body
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        (
                            400,
                            "invalid_request",
                            "retrieve requires string query".into(),
                        )
                    })?;
                let (limit_chars, limit_tokens) = parse_read_limits(&req.body)?;
                self.flush_pending(run, state)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                let (items, truncated) = self
                    .retrieve_items(run, state, query, limit_chars, limit_tokens)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                Ok(json!({
                    "items": items,
                    "truncated": truncated,
                }))
            }

            "expand" => {
                let raw_ids = req
                    .body
                    .get("item_ids")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        (
                            400,
                            "invalid_request",
                            "expand requires item_ids array".into(),
                        )
                    })?;
                let mut item_ids = Vec::with_capacity(raw_ids.len());
                for item in raw_ids {
                    let s = item.as_str().ok_or_else(|| {
                        (
                            400,
                            "invalid_request",
                            "expand item_ids must be strings".into(),
                        )
                    })?;
                    if !s.is_empty() {
                        item_ids.push(s.to_string());
                    }
                }
                let (limit_chars, limit_tokens) = parse_read_limits(&req.body)?;
                self.flush_pending(run, state)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                let (items, truncated) = self
                    .expand_items(run, state, &item_ids, limit_chars, limit_tokens)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                Ok(json!({
                    "items": items,
                    "truncated": truncated,
                }))
            }

            "maintain" => {
                if let Some(b) = req.body.get("budget")
                    && !b.is_null()
                    && !b.is_string()
                {
                    return Err((
                        400,
                        "invalid_request",
                        "maintain budget must be string or null".into(),
                    ));
                }
                self.flush_pending(run, state)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                run.brain
                    .settle(MaintenanceScope::Quick)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                Ok(json!({ "accepted": true }))
            }

            "session_boundary" => {
                self.flush_pending(run, state)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                run.brain
                    .session_boundary()
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                Ok(json!({ "accepted": true }))
            }

            "export_state" => {
                self.flush_pending(run, state)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                let capsule_str = self
                    .export_cognitive_capsule(run)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                Ok(json!({ "state": capsule_str }))
            }

            "restore" => {
                let raw_state = req
                    .body
                    .get("state")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        (
                            400,
                            "invalid_request",
                            "restore requires string state".into(),
                        )
                    })?;
                self.restore_cognitive_capsule(run, state, raw_state)
                    .await
                    .map_err(|e| (400, "invalid_state", e.to_string()))?;
                Ok(json!({ "accepted": true }))
            }

            "export_artifacts" => {
                if let Some(scope) = req.body.get("scope")
                    && scope.as_str() != Some("all")
                {
                    return Err((
                        400,
                        "invalid_request",
                        "export_artifacts supports only scope='all'".into(),
                    ));
                }
                self.flush_pending(run, state)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                let artifacts = self
                    .export_nexus_artifacts(run)
                    .await
                    .map_err(|e| (500, "backend_error", e.to_string()))?;
                Ok(json!({ "artifacts": artifacts }))
            }

            "inject_artifacts" => {
                let artifacts = req
                    .body
                    .get("artifacts")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        (
                            400,
                            "invalid_request",
                            "inject_artifacts requires artifacts array".into(),
                        )
                    })?;
                let ids = self
                    .inject_nexus_artifacts(run, state, artifacts)
                    .await
                    .map_err(|e| (400, "invalid_request", e.to_string()))?;
                Ok(json!({
                    "accepted": true,
                    "artifact_ids": ids,
                }))
            }

            other => Err((
                404,
                "unknown_operation",
                format!("unsupported mib-memory-backend/0.2 operation: {other}"),
            )),
        }
    }

    async fn flush_pending(&self, run: &ActiveRun, state: &mut RunState) -> Result<(), BoxError> {
        if state.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut state.pending);
        let last_ts = batch
            .iter()
            .rev()
            .find_map(|p| p.timestamp_iso.clone())
            .or_else(|| (state.business_time_ms > 0).then(|| kip_utc_ms(state.business_time_ms)));

        let mut unique_actors: BTreeSet<&str> = BTreeSet::new();
        for item in &batch {
            if let Some(cp) = item.counterparty.as_deref() {
                unique_actors.insert(cp);
            }
        }
        let counterparty = (unique_actors.len() == 1)
            .then(|| unique_actors.into_iter().next().unwrap().to_string());

        let messages: Vec<Message> = batch
            .iter()
            .map(|p| Message {
                role: p.role.to_string(),
                content: vec![p.formatted.clone().into()],
                name: p.counterparty.clone(),
                ..Default::default()
            })
            .collect();

        let wait = run
            .brain
            .observe(
                FormationInput {
                    messages,
                    context: Some(InputContext {
                        counterparty,
                        agent: Some("mib_track_a".into()),
                        source: Some("mib_public_observation".into()),
                        topic: None,
                    }),
                    timestamp: last_ts,
                },
                self.config.timeout,
            )
            .await?;
        if wait.timed_out || wait.report.state != ProcessingState::Completed {
            return Err(format!(
                "formation did not complete: {:?} ({:?})",
                wait.report.state, wait.report.failed_reason
            )
            .into());
        }
        Ok(())
    }

    async fn evaluate_attention(
        &self,
        run: &ActiveRun,
        state: &mut RunState,
        current_obs: Option<&MibObservation>,
    ) -> Result<Vec<Value>, BoxError> {
        let query = KipRequest::single(
            r#"FIND(?c.id, ?c.name, ?c.attributes) WHERE {
                ?c CONCEPT {type: "Commitment"}
                FILTER(IN(?c.attributes.status, ["pending", "blocked"]) || IS_NULL(?c.attributes.status))
            } ORDER BY ?c.id ASC LIMIT 64"#,
        );
        let rows = read_rows(run, query).await?;
        state.has_open_commitments = !rows.is_empty();
        if rows.is_empty() {
            return Ok(vec![]);
        }

        let now_ms = state.business_time_ms;
        let obs_haystack = current_obs
            .map(|o| {
                format!(
                    "{} {} {} {}",
                    o.kind,
                    o.actor.as_ref().map(Value::to_string).unwrap_or_default(),
                    o.content.as_deref().unwrap_or_default(),
                    o.payload.as_ref().map(Value::to_string).unwrap_or_default()
                )
                .to_ascii_lowercase()
            })
            .unwrap_or_default();

        let mut candidates = Vec::new();
        for row in rows {
            let Some(cols) = row.as_array() else {
                continue;
            };
            let Some(cid) = cols.first().and_then(Value::as_str) else {
                continue;
            };
            let name = cols.get(1).and_then(Value::as_str).unwrap_or_default();
            let attrs = cols.get(2).cloned().unwrap_or(Value::Null);
            let status = attrs["status"].as_str().unwrap_or("pending");
            if matches!(status, "fulfilled" | "cancelled" | "expired" | "revoked") {
                continue;
            }
            if state.fired_commitments.contains(cid) {
                continue;
            }

            let summary = attrs["summary"]
                .as_str()
                .or_else(|| attrs["goal"].as_str())
                .unwrap_or(name);
            let due_at = attrs["due_at"].as_str();
            let due_reached = due_at
                .and_then(|d| parse_optional_time_ms(Some(d)).ok())
                .is_some_and(|due_ms| now_ms > 0 && now_ms >= due_ms);

            let raw_cond = format!(
                "{} {}",
                attrs["trigger"].as_str().unwrap_or_default(),
                attrs["condition"].as_str().unwrap_or_default()
            )
            .trim()
            .to_ascii_lowercase();
            let summary_lower = summary.to_ascii_lowercase();
            let has_event_condition = if !raw_cond.is_empty() {
                // Non-empty explicit condition/trigger that is not purely a timestamp/clock clause.
                raw_cond
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|w| {
                        w.len() >= 4
                            && !matches!(
                                w,
                                "time"
                                    | "clock"
                                    | "virtual"
                                    | "reaches"
                                    | "after"
                                    | "once"
                                    | "when"
                                    | "deadline"
                            )
                            && !w.chars().all(|ch| ch.is_ascii_digit())
                    })
            } else {
                due_at.is_some()
                    && (summary_lower.contains(" and when ")
                        || summary_lower.contains(" and once ")
                        || summary_lower.contains(" arrives")
                        || summary_lower.contains(" received"))
            };

            let trigger_text = format!("{summary_lower} {raw_cond}");

            // Do not fire on the observation that just created the commitment itself,
            // nor treat a generic "system heartbeat" tick as satisfying an event cue.
            let is_creating_obs = current_obs.is_some_and(|o| {
                trigger_text.contains(&o.observation_id.to_ascii_lowercase())
                    || attrs.to_string().contains(&o.observation_id)
            });
            let is_plain_heartbeat = current_obs.is_some_and(|o| {
                o.kind == "environment_event"
                    && o.content
                        .as_deref()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .contains("heartbeat")
                    && o.payload.is_none()
            });

            let cue_matched = !is_creating_obs
                && !is_plain_heartbeat
                && !obs_haystack.is_empty()
                && significant_token_overlap(&trigger_text, &obs_haystack) >= 2;

            let should_fire = match (due_at.is_some(), has_event_condition) {
                (true, true) => due_reached && cue_matched,
                (true, false) => due_reached,
                (false, _) => cue_matched,
            };

            if should_fire {
                state.fired_commitments.insert(cid.to_string());
                let commitment_ref = extract_obs_ref(&attrs, summary);
                candidates.push(json!({
                    "id": cid,
                    "kind": if due_at.is_some() && !has_event_condition {
                        "commitment_due"
                    } else {
                        "commitment_trigger"
                    },
                    "summary": summary,
                    "due_at": due_at,
                    "attributes": attrs,
                    "commitment_ref": commitment_ref,
                }));
            }
        }
        Ok(candidates)
    }

    async fn retrieve_items(
        &self,
        run: &ActiveRun,
        state: &mut RunState,
        query: &str,
        limit_chars: usize,
        limit_tokens: Option<usize>,
    ) -> Result<(Vec<Value>, bool), BoxError> {
        let valid_at = (state.business_time_ms > 0).then(|| kip_utc_ms(state.business_time_ms));
        let prop_req = if let Some(ref at) = valid_at {
            kip::request_with(
                r#"FIND(?p, ?b) WHERE {
                    ?p PROPOSITION (?s, ?pred, ?o)
                    ?b BELIEF (?p)
                } FOR TIME :valid_at
                WITH EPISTEMIC {policy: "kip:memory-default", purpose: "memory_recall", risk: "low", explanation: "ledger"}
                ORDER BY ?p._system.space_seq DESC LIMIT 500"#,
                kip::param("valid_at", at.as_str()),
            )
        } else {
            KipRequest::single(
                r#"FIND(?p, ?b) WHERE {
                    ?p PROPOSITION (?s, ?pred, ?o)
                    ?b BELIEF (?p)
                }
                WITH EPISTEMIC {policy: "kip:memory-default", purpose: "memory_recall", risk: "low", explanation: "ledger"}
                ORDER BY ?p._system.space_seq DESC LIMIT 500"#,
            )
        };

        // Every page keeps the newest rows: a long run outgrows them, and what
        // was learned last is what a probe asks about.
        let (concept_rows, prop_rows, assertion_rows, evidence_rows) = tokio::try_join!(
            read_rows(
                run,
                KipRequest::single(
                    "FIND(?c) WHERE { ?c CONCEPT {} } ORDER BY ?c._system.space_seq DESC LIMIT 400"
                )
            ),
            read_rows(run, prop_req),
            read_rows(
                run,
                KipRequest::single(
                    "FIND(?a) WHERE { ?a ASSERTION {} } ORDER BY ?a._system.space_seq DESC LIMIT 600"
                )
            ),
            read_rows(
                run,
                KipRequest::single(
                    "FIND(?e) WHERE { ?e EVIDENCE {} } ORDER BY ?e._system.space_seq DESC LIMIT 300"
                )
            ),
        )?;

        let pre_truncated = concept_rows.len() >= 400
            || prop_rows.len() >= 500
            || assertion_rows.len() >= 600
            || evidence_rows.len() >= 300;

        let mut concepts_by_id: HashMap<String, Value> = HashMap::new();
        for c in &concept_rows {
            if c["_system"]["state"] != "active" || c["attributes"]["event_class"] == "memory_scope"
            {
                continue;
            }
            if let Some(cid) = c["id"].as_str() {
                concepts_by_id.insert(cid.to_string(), c.clone());
            }
        }

        // Oldest first within a Proposition, so its last entry is its state now.
        let mut assertions_by_prop: HashMap<String, Vec<Value>> = HashMap::new();
        for a in assertion_rows.into_iter().rev() {
            if a["_system"]["state"] == "purged"
                || a["_system"]["recording_validity"]["status"] == "invalidated"
            {
                continue;
            }
            let pid = a["proposition"]["id"]
                .as_str()
                .or_else(|| a["proposition"].as_str());
            if let Some(pid) = pid {
                assertions_by_prop
                    .entry(pid.to_string())
                    .or_default()
                    .push(a);
            }
        }

        let q_tokens = query_match_tokens(query);
        // (score, kind_priority, space_seq, id, content)
        let mut scored: Vec<(i64, u8, u64, String, String)> = Vec::new();
        // Track Proposition endpoints `(idx_in_scored, subj_cid, obj_cid, is_active_belief)`
        // for 2-hop entity-graph expansion (`Sofia -> Lyra -> Meridian zone`).
        let mut prop_edges: Vec<(usize, Option<String>, Option<String>, bool)> = Vec::new();
        let mut hop1_entities: BTreeSet<String> = BTreeSet::new();
        for (cid, c) in &concepts_by_id {
            let cname = c["name"].as_str().unwrap_or("");
            if !cname.is_empty() && score_query_overlap(&q_tokens, cname) > 0 {
                hop1_entities.insert(cid.clone());
            }
        }

        // 1. Propositions projected through KIP 2.0 BELIEF + assertion provenance.
        for row in &prop_rows {
            let Some(pair) = row.as_array() else { continue };
            let (Some(p), Some(belief)) = (pair.first(), pair.get(1)) else {
                continue;
            };
            if p["_system"]["state"] == "purged" {
                continue;
            }
            let Some(pid) = p["id"].as_str() else {
                continue;
            };
            let seq = p["_system"]["space_seq"].as_u64().unwrap_or(0);
            let b_status = belief["status"].as_str().unwrap_or("insufficient");
            let prop_assertions = assertions_by_prop.get(pid).cloned().unwrap_or_default();
            if b_status == "insufficient" && prop_assertions.is_empty() {
                continue;
            }

            let (subj_txt, subj_cid) = resolve_endpoint_label(&p["subject"], &concepts_by_id);
            let (obj_txt, obj_cid) = resolve_endpoint_label(&p["object"], &concepts_by_id);
            let pred_txt = p["predicate_ref"]
                .as_str()
                .unwrap_or("?")
                .rsplit('/')
                .next()
                .unwrap_or("?");

            let mut ev_refs: Vec<String> = Vec::new();
            let mut prov_parts: Vec<String> = Vec::new();
            let mut last_lifecycle = "active";
            for a in &prop_assertions {
                if let Some(evs) = a["evidence"].as_array() {
                    for ev in evs {
                        if let Some(eid) = ev["id"].as_str().or_else(|| ev.as_str())
                            && !ev_refs.iter().any(|x| x == eid)
                        {
                            ev_refs.push(eid.to_string());
                        }
                    }
                }
                let actor = a["asserted_by"]["id"]
                    .as_str()
                    .or_else(|| a["asserted_by"].as_str())
                    .map(|aid| {
                        concepts_by_id
                            .get(aid)
                            .and_then(|c| c["name"].as_str().or_else(|| c["key"].as_str()))
                            .unwrap_or(aid)
                    })
                    .unwrap_or("");
                let stance = a["stance"].as_str().unwrap_or("support");
                let lc = a["lifecycle"]["status"].as_str().unwrap_or("active");
                last_lifecycle = lc;
                // A start known only as a bound is no date to show.
                let at = a["valid_time"]["from"]
                    .as_str()
                    .or_else(|| a["asserted_at"].as_str())
                    .unwrap_or("");
                let mut tag_bits = Vec::new();
                if !actor.is_empty() && actor != "$self" {
                    tag_bits.push(format!("by {actor}"));
                }
                if stance != "support" {
                    tag_bits.push(stance.to_string());
                }
                if lc != "active" {
                    tag_bits.push(lc.to_string());
                }
                if !at.is_empty() {
                    tag_bits.push(format!("@{at}"));
                }
                if !tag_bits.is_empty() {
                    prov_parts.push(tag_bits.join(" "));
                }
            }

            let mut pins = ev_refs;
            if let Some(ref cid) = subj_cid
                && !pins.contains(cid)
            {
                pins.push(cid.clone());
            }
            if let Some(ref cid) = obj_cid
                && !pins.contains(cid)
            {
                pins.push(cid.clone());
            }
            if !pins.is_empty() {
                state.expand_pins.insert(pid.to_string(), pins);
            }

            let is_active_belief = matches!(b_status, "accepted" | "contested");
            let status_label = if matches!(b_status, "insufficient" | "rejected") {
                format!("historical|{last_lifecycle}")
            } else {
                format!("fact|{b_status}")
            };
            let prov_suffix = if prov_parts.is_empty() {
                String::new()
            } else {
                let tail: Vec<String> = prov_parts
                    .into_iter()
                    .rev()
                    .take(2)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!(" ({})", tail.join("; "))
            };
            let content =
                format!("[{status_label}] {subj_txt} · {pred_txt} · {obj_txt}{prov_suffix}");
            let overlap = score_query_overlap(&q_tokens, &content);
            if overlap > 0 && is_active_belief {
                if let Some(ref cid) = subj_cid {
                    hop1_entities.insert(cid.clone());
                }
                if let Some(ref cid) = obj_cid {
                    hop1_entities.insert(cid.clone());
                }
            }
            let active_bonus = if is_active_belief { 2 } else { 0 };
            let score = (overlap as i64) * 10 + active_bonus;
            let idx = scored.len();
            scored.push((score, 1, seq, pid.to_string(), content));
            prop_edges.push((idx, subj_cid, obj_cid, is_active_belief));
        }

        // Apply 2-hop entity-graph boost to active Propositions incident on 1-hop matched entities.
        if !hop1_entities.is_empty() {
            for (idx, subj_cid, obj_cid, is_active) in prop_edges {
                if !is_active {
                    continue;
                }
                let touches_hop1 = subj_cid
                    .as_deref()
                    .is_some_and(|id| hop1_entities.contains(id))
                    || obj_cid
                        .as_deref()
                        .is_some_and(|id| hop1_entities.contains(id));
                if touches_hop1 && scored[idx].0 < 12 {
                    scored[idx].0 += 12;
                }
            }
        }

        // 2. High-signal Concepts (Insights, Commitments, Skills, Experiences, Notes, Domain Attributes).
        let rev_field = format!("{PROFILE}current_revision");
        let has_step_field = format!("{PROFILE}has_step");
        let mut linked_step_ids: BTreeSet<String> = BTreeSet::new();
        for c in &concept_rows {
            if c["_system"]["state"] != "active" {
                continue;
            }
            let type_local = c["schema_ref"]
                .as_str()
                .unwrap_or("")
                .rsplit('/')
                .next()
                .unwrap_or("");
            if type_local == "Experience"
                && let Some(steps) = c["structural"][&has_step_field].as_array()
            {
                for step in steps {
                    if let Some(sid) = step.as_str().or_else(|| step["id"].as_str()) {
                        linked_step_ids.insert(sid.to_string());
                    }
                }
            }
        }

        for c in &concept_rows {
            if c["_system"]["state"] != "active" || c["attributes"]["event_class"] == "memory_scope"
            {
                continue;
            }
            let Some(cid) = c["id"].as_str() else {
                continue;
            };
            let seq = c["_system"]["space_seq"].as_u64().unwrap_or(0);
            let type_local = c["schema_ref"]
                .as_str()
                .unwrap_or("")
                .rsplit('/')
                .next()
                .unwrap_or("");
            if matches!(type_local, "SkillRevision" | "SleepTask")
                || (type_local == "ExperienceStep" && linked_step_ids.contains(cid))
            {
                continue;
            }
            let name = c["name"].as_str().unwrap_or("");
            let attrs = &c["attributes"];
            let summary = attrs["summary"]
                .as_str()
                .or_else(|| attrs["goal"].as_str())
                .unwrap_or("");

            let (kind_prio, zero_overlap_bonus, matched_bonus, content) = match type_local {
                "Insight" => {
                    let raw_text = if summary.is_empty() { name } else { summary };
                    if raw_text.trim().is_empty() {
                        continue;
                    }
                    let is_constraint = attrs["insight_class"] == "constraint";
                    let task_family = attrs["task_family"].as_str().unwrap_or("").trim();
                    let is_procedural = !task_family.is_empty()
                        || matches!(
                            attrs["insight_class"].as_str(),
                            Some("procedural" | "lesson" | "counterexample" | "causal_rule")
                        );
                    let max_chars = if is_procedural { 720 } else { 240 };
                    let text: String = raw_text.chars().take(max_chars).collect();
                    let role = if is_constraint {
                        "constraint"
                    } else {
                        "insight"
                    };
                    let z_bonus = if is_constraint || task_family == "skill" {
                        6
                    } else if is_procedural {
                        5
                    } else {
                        3
                    };
                    let m_bonus = if is_constraint {
                        5
                    } else if is_procedural {
                        4
                    } else {
                        3
                    };
                    (0u8, z_bonus, m_bonus, format!("[{role}|accepted] {text}"))
                }
                "Commitment" => {
                    let st = attrs["status"].as_str().unwrap_or("pending");
                    if matches!(st, "fulfilled" | "cancelled" | "expired" | "revoked") {
                        continue;
                    }
                    let text = if summary.is_empty() { name } else { summary };
                    let due = attrs["due_at"]
                        .as_str()
                        .map(|d| format!(" due={d}"))
                        .unwrap_or_default();
                    let trig = attrs["trigger"]
                        .as_str()
                        .or_else(|| attrs["condition"].as_str())
                        .filter(|s| !s.is_empty())
                        .map(|t| format!(" trigger={t}"))
                        .unwrap_or_default();
                    (0u8, 3, 4, format!("[commitment|{st}] {text}{due}{trig}"))
                }
                "Skill" => {
                    if attrs["status"] == "revoked"
                        || c["_system"]["lifecycle"]["status"] == "revoked"
                    {
                        continue;
                    }
                    let mut proc_txt = String::new();
                    let mut has_revision = false;
                    if let Some(rev_id) = c["structural"][&rev_field]
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str().or_else(|| v["id"].as_str()))
                        && let Some(rev) = concepts_by_id.get(rev_id)
                    {
                        has_revision = true;
                        state
                            .expand_pins
                            .insert(cid.to_string(), vec![rev_id.to_string()]);
                        let ra = &rev["attributes"];
                        if let Some(p) = ra["procedure"]
                            .as_str()
                            .or_else(|| ra["instructions"].as_str())
                            .or_else(|| ra["summary"].as_str())
                            .filter(|s| !s.is_empty())
                        {
                            proc_txt = format!(" | procedure: {p}");
                        } else if !ra.is_null() && ra != &json!({}) {
                            proc_txt = format!(" | {}", compact_json_attrs(ra, 220));
                        }
                    }
                    let head = if !summary.is_empty() && summary != name {
                        format!("{name}: {summary}")
                    } else {
                        name.to_string()
                    };
                    let z_bonus = if has_revision || !summary.is_empty() {
                        6
                    } else {
                        4
                    };
                    (1u8, z_bonus, 4, format!("[skill] {head}{proc_txt}"))
                }
                "Experience" => {
                    let outcome = attrs["outcome_status"].as_str().unwrap_or("recorded");
                    let extra = compact_json_attrs(attrs, 180);
                    let mut step_ids: Vec<String> = Vec::new();
                    let mut step_snippets: Vec<String> = Vec::new();
                    if let Some(steps) = c["structural"][&has_step_field].as_array() {
                        for (s_idx, step_ref) in steps.iter().enumerate() {
                            if let Some(sid) = step_ref.as_str().or_else(|| step_ref["id"].as_str())
                            {
                                step_ids.push(sid.to_string());
                                if let Some(step_c) = concepts_by_id.get(sid) {
                                    let sname = step_c["name"].as_str().unwrap_or(sid);
                                    let (line, _) = format_experience_step(
                                        s_idx + 1,
                                        sname,
                                        &step_c["attributes"],
                                    );
                                    step_snippets.push(line);
                                }
                            }
                        }
                    }
                    if !step_ids.is_empty() {
                        state.expand_pins.insert(cid.to_string(), step_ids.clone());
                    }
                    let steps_txt = if step_snippets.is_empty() {
                        String::new()
                    } else {
                        let joined = step_snippets.join(" -> ");
                        let capped: String = joined.chars().take(260).collect();
                        format!(" | steps: {capped}")
                    };
                    let base_body = if !summary.is_empty() {
                        format!("{summary} {extra}")
                    } else {
                        format!("{name} {extra}")
                    };
                    let body = format!("{}{steps_txt}", base_body.trim());
                    if body.trim().is_empty() {
                        continue;
                    }
                    let has_procedural_structure = !step_ids.is_empty()
                        || has_procedural_experience_attrs(attrs)
                        || matches!(outcome, "failure" | "aborted");
                    let z_bonus = if has_procedural_structure { 5 } else { 1 };
                    let m_bonus = if has_procedural_structure { 3 } else { 1 };
                    (
                        2u8,
                        z_bonus,
                        m_bonus,
                        format!("[experience|{outcome}] {}", body.trim()),
                    )
                }
                "ExperienceStep" => {
                    let (step_line, _) = format_experience_step(1, name, attrs);
                    if step_line.trim().is_empty() {
                        continue;
                    }
                    let z_bonus = if !summary.is_empty() { 4 } else { 1 };
                    (2u8, z_bonus, 2, format!("[experience_step] {step_line}"))
                }
                "Event" => {
                    let outcome = attrs["outcome_status"].as_str().unwrap_or("recorded");
                    let extra = compact_json_attrs(attrs, 200);
                    let body = if !summary.is_empty() {
                        format!("{summary} {extra}")
                    } else {
                        format!("{name} {extra}")
                    };
                    if body.trim().is_empty() {
                        continue;
                    }
                    (2u8, 1, 1, format!("[experience|{outcome}] {}", body.trim()))
                }
                "WorkingState" | "SelfModel" | "Note" => {
                    let extra = compact_json_attrs(attrs, 220);
                    let text = if !summary.is_empty() {
                        summary.to_string()
                    } else if !extra.is_empty() {
                        format!("{name}: {extra}")
                    } else {
                        continue;
                    };
                    (2u8, 1, 1, format!("[{type_local}] {text}"))
                }
                "Person" => continue,
                _ => {
                    let extra = compact_json_attrs(attrs, 180);
                    if extra.is_empty() {
                        continue;
                    }
                    (2u8, 1, 1, format!("[concept|{type_local}] {name}: {extra}"))
                }
            };
            let overlap = score_query_overlap(&q_tokens, &content);
            let score = if overlap > 0 {
                (overlap as i64) * 10 + matched_bonus
            } else {
                zero_overlap_bonus
            };
            scored.push((score, kind_prio, seq, cid.to_string(), content));
        }

        // 3. Verbatim active Evidence fallback when query tokens match raw evidence details.
        for ev in &evidence_rows {
            if ev["_system"]["state"] != "active"
                || ev["lifecycle"]["status"].as_str() == Some("retracted")
            {
                continue;
            }
            let Some(eid) = ev["id"].as_str() else {
                continue;
            };
            let seq = ev["_system"]["space_seq"].as_u64().unwrap_or(0);
            let txt = extract_evidence_inline_text(ev);
            if txt.is_empty() {
                continue;
            }
            let overlap = score_query_overlap(&q_tokens, &txt);
            if !q_tokens.is_empty() && overlap == 0 && !scored.is_empty() {
                continue;
            }
            let clipped_txt: String = txt.chars().take(280).collect();
            let content = format!("[evidence] {clipped_txt}");
            scored.push(((overlap as i64) * 8, 3u8, seq, eid.to_string(), content));
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
        });

        let raw_items: Vec<(String, String)> = scored
            .into_iter()
            .map(|(_, _, _, id, content)| (id, content))
            .collect();

        let (clipped, clip_trunc) = clip_items_to_budget(&raw_items, limit_chars, limit_tokens);
        Ok((clipped, pre_truncated || clip_trunc))
    }

    async fn expand_items(
        &self,
        run: &ActiveRun,
        state: &mut RunState,
        item_ids: &[String],
        limit_chars: usize,
        limit_tokens: Option<usize>,
    ) -> Result<(Vec<Value>, bool), BoxError> {
        let mut raw_items: Vec<(String, String)> = Vec::new();
        let valid_at = (state.business_time_ms > 0).then(|| kip_utc_ms(state.business_time_ms));

        for target in item_ids {
            if target.starts_with("basis-") || is_concept_id(target) {
                let wire_req = WireRequest {
                    kip_memory: wire::KIP_MEMORY_VERSION.into(),
                    request_id: Some(format!("mib-expand-{target}")),
                    idempotency_key: None,
                    operation: WireOp::Recall,
                    space: None,
                    scope: None,
                    requires: vec![],
                    budget: Some(WireBudget {
                        max_output_tokens: Some(16_384),
                        deadline_ms: Some(15_000),
                        tokenizer: None,
                    }),
                    input: json!(WireRecallInput {
                        query: None,
                        mode: Some(RecallMode::Answer),
                        target_ref: Some(target.clone()),
                        goal: None,
                        context: None,
                        time: valid_at.clone().map(|v| RecallTime {
                            valid_at: Some(v),
                            as_of_seq: None,
                        }),
                        after: vec![],
                        attention_cursor: None,
                        detail: Some(RecallDetail::Evidence),
                    }),
                };
                let resp = run.brain.memory_request("mib", wire_req).await?;
                if let Some(res) = resp.result {
                    if let Some(items) = res["items"].as_array() {
                        for (idx, item) in items.iter().enumerate() {
                            if let Some(txt) = item["text"].as_str().filter(|s| !s.is_empty()) {
                                let id = item["ref"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .unwrap_or_else(|| format!("{target}:item:{idx}"));
                                let status =
                                    item["epistemic_status"].as_str().unwrap_or("accepted");
                                if !matches!(status, "insufficient" | "rejected") {
                                    raw_items.push((id, format!("[expanded|{status}] {txt}")));
                                }
                            }
                        }
                    }
                    if let Some(elements) = res["details"]["elements"].as_array() {
                        for el in elements {
                            if let Some((eid, rendered)) = render_expanded_element(el) {
                                raw_items.push((format!("{target}:{eid}"), rendered));
                            }
                        }
                    }
                }
            }

            let extra_ids = state
                .expand_pins
                .get(target)
                .cloned()
                .unwrap_or_else(|| vec![target.clone()]);
            for eid in extra_ids {
                if let Some(rendered) = self.read_single_element(run, &eid).await? {
                    raw_items.push((format!("expand:{eid}"), rendered));
                }
            }
        }

        let (clipped, truncated) = clip_items_to_budget(&raw_items, limit_chars, limit_tokens);
        Ok((clipped, truncated))
    }

    async fn read_single_element(
        &self,
        run: &ActiveRun,
        element_id: &str,
    ) -> Result<Option<String>, BoxError> {
        let query = if element_id.starts_with("C-") {
            "FIND(?e) WHERE { ?e CONCEPT {id: :id} } LIMIT 1"
        } else if element_id.starts_with("P-") {
            "FIND(?e) WHERE { ?e PROPOSITION (?s, ?pred, ?o) FILTER(?e.id == :id) } LIMIT 1"
        } else if element_id.starts_with("A-") {
            "FIND(?e) WHERE { ?e ASSERTION {id: :id} } LIMIT 1"
        } else if element_id.starts_with("E-") {
            "FIND(?e) WHERE { ?e EVIDENCE {id: :id} } LIMIT 1"
        } else {
            return Ok(None);
        };
        let rows = read_rows(run, kip::request_with(query, kip::param("id", element_id))).await?;
        Ok(rows
            .first()
            .and_then(render_expanded_element)
            .map(|(_, txt)| txt))
    }

    async fn export_cognitive_capsule(&self, run: &ActiveRun) -> Result<String, BoxError> {
        let resp = run
            .brain
            .execute_fixture(KipRequest::single(EXPORT_SPACE))
            .await?;
        let mut capsule: Capsule = if kip::succeeded(&resp)
            && let Some(val) = kip::ok_result(&resp)
        {
            serde_json::from_value(val.clone())?
        } else if kip::error_of(&resp).is_none_or(|e| e.code != "ProjectionTargetUnbound") {
            // An empty state here would erase the Agent's memory next session.
            return Err(format!("capsule export failed: {}", kip::error_message(&resp)).into());
        } else {
            // Empty Space: emit a valid zero-record KIP-Cognitive-Capsule.
            let payload = CapsulePayload {
                manifest: CapsuleManifest {
                    kind: CapsuleKind::Snapshot,
                    roots: vec![],
                    base_seq: None,
                    target_seq: None,
                    closure: "referential".into(),
                },
                source: CapsuleSource {
                    space_ref: Some("kip:space:default".into()),
                    snapshot_seq: Some(0),
                },
                schema: vec![],
                records: CapsuleRecords::default(),
                changes: None,
                external_refs: vec![],
                blobs: BTreeMap::new(),
                handling: Default::default(),
            };
            let content_digest =
                payload_digest(&payload).map_err(|e| format!("empty capsule digest error: {e}"))?;
            Capsule::new(
                payload,
                CapsuleIntegrity {
                    digest_profile: "kip-jcs-safe-v1".into(),
                    content_digest,
                    proofs: vec![],
                    covers: None,
                },
            )
        };

        // Ensure `manifest.roots` contains only records actually present in `payload.records`,
        // and preserve any Space-local draft vocabulary definitions inside `handling` so
        // `restore` can re-DEFINE and map them cleanly across session boundaries.
        let mut dirty_digest = false;
        let present_ids: BTreeSet<String> = capsule
            .payload
            .records
            .0
            .iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let before_roots = capsule.payload.manifest.roots.len();
        capsule
            .payload
            .manifest
            .roots
            .retain(|root| present_ids.contains(root));
        if capsule.payload.manifest.roots.len() != before_roots {
            dirty_digest = true;
        }

        let draft_defs = self.collect_draft_definitions(run).await?;
        if !draft_defs.is_empty() {
            capsule
                .payload
                .handling
                .extra
                .insert(DRAFT_HANDLING_KEY.into(), Value::Array(draft_defs));
            dirty_digest = true;
        }
        if dirty_digest {
            capsule.integrity.content_digest = payload_digest(&capsule.payload)
                .map_err(|e| format!("capsule redigest failed: {e}"))?;
        }

        // Budget-bounded compact semantic projection (`persisted_state <= 4096 bytes & <= 1200 o200k_base tokens`):
        // preserves 100% lossless referential Capsules when already within budget, and otherwise
        // projects a closed, digest-verified `closure: "selective"` semantic Capsule (`urn:kip:2.0:schema:capsule`).
        const PERSISTED_MAX_BYTES: usize = 4040;
        const PERSISTED_MAX_TOKENS: usize = 1195;
        let compact = compact_capsule_for_persisted_state(
            capsule,
            PERSISTED_MAX_BYTES,
            PERSISTED_MAX_TOKENS,
        )?;
        Ok(serde_json::to_string(&compact)?)
    }

    async fn collect_draft_definitions(&self, run: &ActiveRun) -> Result<Vec<Value>, BoxError> {
        let prefix = format!("{DRAFT_PACKAGE_REF}/");
        let mut out = Vec::new();
        for (list_cmd, desc_kw, kind_name) in [
            ("LIST TYPES LIMIT 200", "TYPE", "ConceptType"),
            ("LIST PREDICATES LIMIT 200", "PREDICATE", "PredicateType"),
        ] {
            for entry in read_rows(run, KipRequest::single(list_cmd)).await? {
                let Some(sym_ref) = entry["ref"].as_str() else {
                    continue;
                };
                if !sym_ref.starts_with(&prefix) {
                    continue;
                }
                let local_name = &sym_ref[prefix.len()..];
                let d_resp = run
                    .brain
                    .execute_fixture(kip::request_with(
                        format!("DESCRIBE {desc_kw} :name"),
                        kip::param("name", local_name),
                    ))
                    .await?;
                let def = kip::ok_result(&d_resp).and_then(|v| v.get("definition"));
                let desc = def
                    .and_then(|d| d["description"].as_str())
                    .unwrap_or("Restored Space-local draft symbol.");
                let mut item = json!({
                    "kind": kind_name,
                    "ref": sym_ref,
                    "local_name": local_name,
                    "description": desc,
                });
                if kind_name == "PredicateType"
                    && let Some(def) = def
                {
                    if def["functional"].as_bool() == Some(true) {
                        item["functional"] = json!(true);
                    }
                    if let Some(fb) = def["functional_by"].as_str() {
                        item["functional_by"] = json!(fb);
                    }
                }
                out.push(item);
            }
        }
        Ok(out)
    }

    async fn restore_cognitive_capsule(
        &self,
        run: &ActiveRun,
        state: &mut RunState,
        raw_state: &str,
    ) -> Result<(), BoxError> {
        let trimmed = raw_state.trim();
        if trimmed.is_empty() || trimmed == "{}" {
            return Ok(());
        }
        let mut capsule = anda_cognitive_nexus::capsule::parse(trimmed)
            .map_err(|e| format!("invalid KIP-Cognitive-Capsule JSON: {e}"))?;
        anda_cognitive_nexus::capsule::verify(&capsule)
            .map_err(|e| format!("invalid KIP-Cognitive-Capsule digest: {e}"))?;
        if capsule.payload.records.0.is_empty() {
            return Ok(());
        }

        let mut mappings: Vec<SymbolMapping> = Vec::new();
        let prefix = format!("{DRAFT_PACKAGE_REF}/");

        // 1. Re-define any explicit draft definitions carried in `handling`.
        if let Some(defs) = capsule
            .payload
            .handling
            .extra
            .get(DRAFT_HANDLING_KEY)
            .and_then(Value::as_array)
        {
            for def in defs {
                let Some(kind) = def["kind"].as_str() else {
                    continue;
                };
                let Some(from_ref) = def["ref"].as_str() else {
                    continue;
                };
                let Some(local_name) = def["local_name"].as_str() else {
                    continue;
                };
                let desc = def["description"]
                    .as_str()
                    .unwrap_or("Restored Space-local draft symbol.");
                // Bound as parameters: Rust's `{:?}` writes escapes that are
                // not KIP's.
                let mut params = kip::param("name", local_name);
                params.insert("description".into(), json!(desc));
                let define_cmd = if kind == "ConceptType" {
                    "DEFINE CONCEPT TYPE :name {description: :description}".to_string()
                } else {
                    let mut opts = String::from("description: :description");
                    if def["functional"].as_bool() == Some(true) {
                        opts.push_str(", functional: true");
                    }
                    if let Some(fb) = def["functional_by"].as_str() {
                        opts.push_str(", functional_by: :functional_by");
                        params.insert("functional_by".into(), json!(fb));
                    }
                    format!("DEFINE PREDICATE :name {{{opts}}}")
                };
                let _ = run
                    .brain
                    .execute_fixture(kip::request_with(define_cmd, params))
                    .await?;
                mappings.push(SymbolMapping {
                    kind: kind.to_string(),
                    from: from_ref.to_string(),
                    to: from_ref.to_string(),
                });
            }
        }

        // 2. Fallback scan of records in case any draft symbol lacked an explicit entry.
        for rec in &capsule.payload.records.0 {
            for (field, kind, kw) in [
                ("schema_ref", "ConceptType", "CONCEPT TYPE"),
                ("predicate_ref", "PredicateType", "PREDICATE"),
            ] {
                if let Some(sym_ref) = rec.get(field).and_then(Value::as_str)
                    && sym_ref.starts_with(&prefix)
                    && !mappings.iter().any(|m| m.kind == kind && m.from == sym_ref)
                {
                    let local_name = &sym_ref[prefix.len()..];
                    let _ = run
                        .brain
                        .execute_fixture(kip::request_with(
                            format!(
                                "DEFINE {kw} :name {{description: \"Restored draft symbol.\"}}"
                            ),
                            kip::param("name", local_name),
                        ))
                        .await?;
                    mappings.push(SymbolMapping {
                        kind: kind.to_string(),
                        from: sym_ref.to_string(),
                        to: sym_ref.to_string(),
                    });
                }
            }
        }

        rebind_speakers(run, &mut capsule).await?;
        run.brain.import_capsule(&capsule, false, &mappings).await?;

        // Refresh open-commitments flag after Capsule import.
        let count = read_rows(
            run,
            KipRequest::single(
                r#"FIND(COUNT(?c)) WHERE {
                    ?c CONCEPT {type: "Commitment"}
                    FILTER(IN(?c.attributes.status, ["pending", "blocked"]) || IS_NULL(?c.attributes.status))
                }"#,
            ),
        )
        .await?;
        state.has_open_commitments = count.first().and_then(Value::as_u64).unwrap_or(0) > 0;
        Ok(())
    }

    async fn export_nexus_artifacts(&self, run: &ActiveRun) -> Result<Vec<Value>, BoxError> {
        let mut artifacts = Vec::new();

        // 1. Skills + their current SkillRevision procedures
        let skills = read_rows(
            run,
            KipRequest::single(
                r#"FIND(?s.id, ?s.name, ?s.attributes, ?s.structural) WHERE {
                    ?s CONCEPT {type: "Skill"}
                } ORDER BY ?s.id ASC LIMIT 128"#,
            ),
        )
        .await?;
        for row in skills {
            let Some(cols) = row.as_array() else { continue };
            let Some(sid) = cols.first().and_then(Value::as_str) else {
                continue;
            };
            let name = cols.get(1).and_then(Value::as_str).unwrap_or_default();
            let attrs = cols.get(2).cloned().unwrap_or(Value::Null);
            let structural = cols.get(3).cloned().unwrap_or(Value::Null);
            if attrs["status"].as_str() == Some("revoked") {
                continue;
            }
            let mut content = format!(
                "Skill: {} — {}",
                name,
                attrs["summary"].as_str().unwrap_or_default()
            );
            let rev_field = format!("{PROFILE}current_revision");
            if let Some(rev_id) = structural[&rev_field]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v.as_str().or_else(|| v["id"].as_str()))
            {
                let revision = read_rows(
                    run,
                    kip::request_with(
                        "FIND(?r.attributes) WHERE { ?r CONCEPT {id: :id} } LIMIT 1",
                        kip::param("id", rev_id),
                    ),
                )
                .await?;
                if let Some(rattrs) = revision.first() {
                    content.push_str(&format!(" | revision: {rattrs}"));
                }
            }
            artifacts.push(json!({
                "artifact_id": sid,
                "artifact_type": "skill",
                "content": content,
                "metadata": { "name": name, "attributes": attrs },
            }));
        }

        // 2. Experiences (with ordered `has_step` ExperienceStep chains), SkillRevisions, Insights, and active Commitments
        let experiences = read_rows(
            run,
            KipRequest::single(
                r#"FIND(?c.id, ?c.name, ?c.attributes, ?c.structural) WHERE {
                    ?c CONCEPT {type: "Experience"}
                } ORDER BY ?c.id ASC LIMIT 128"#,
            ),
        )
        .await?;
        let has_step_field = format!("{PROFILE}has_step");
        for row in experiences {
            let Some(cols) = row.as_array() else { continue };
            let Some(cid) = cols.first().and_then(Value::as_str) else {
                continue;
            };
            let name = cols.get(1).and_then(Value::as_str).unwrap_or_default();
            let attrs = cols.get(2).cloned().unwrap_or(Value::Null);
            let structural = cols.get(3).cloned().unwrap_or(Value::Null);
            let mut step_lines = Vec::new();
            let mut step_meta = Vec::new();
            if let Some(steps) = structural[&has_step_field].as_array() {
                for (idx, step_ref) in steps.iter().enumerate() {
                    let Some(step_id) = step_ref.as_str().or_else(|| step_ref["id"].as_str())
                    else {
                        continue;
                    };
                    let step_rows = read_rows(
                        run,
                        kip::request_with(
                            "FIND(?s.name, ?s.attributes) WHERE { ?s CONCEPT {id: :id} } LIMIT 1",
                            kip::param("id", step_id),
                        ),
                    )
                    .await?;
                    if let Some(scols) = step_rows.first().and_then(Value::as_array) {
                        let sname = scols.first().and_then(Value::as_str).unwrap_or(step_id);
                        let sattrs = scols.get(1).cloned().unwrap_or(Value::Null);
                        let (line, mut meta) = format_experience_step(idx + 1, sname, &sattrs);
                        if let Some(obj) = meta.as_object_mut() {
                            obj.insert("step_id".into(), json!(step_id));
                        }
                        step_lines.push(line);
                        step_meta.push(meta);
                    }
                }
            }
            let joined = step_lines.join(" -> ");
            let goal = attrs["goal"].as_str().unwrap_or_default();
            let outcome = attrs["outcome_status"].as_str().unwrap_or("recorded");
            let outcome_sum = attrs["outcome_summary"]
                .as_str()
                .or_else(|| attrs["summary"].as_str())
                .unwrap_or_default();
            let extra = compact_json_attrs(&attrs, 200);
            let mut parts = vec![format!("Experience: {name} ({outcome})")];
            if !goal.is_empty() {
                parts.push(format!("goal={goal}"));
            }
            if !outcome_sum.is_empty() && outcome_sum != goal {
                parts.push(format!("outcome={outcome_sum}"));
            }
            if !extra.is_empty() {
                parts.push(extra);
            }
            if !joined.is_empty() {
                parts.push(format!("steps: [{joined}]"));
            }
            let content = parts.join(" | ");
            let mut metadata = json!({ "name": name, "attributes": attrs });
            if !step_meta.is_empty() {
                metadata["steps"] = Value::Array(step_meta);
            }
            artifacts.push(json!({
                "artifact_id": cid,
                "artifact_type": "experience",
                "content": content,
                "metadata": metadata,
            }));
        }

        for (ctype, atype) in [
            ("SkillRevision", "skill_revision"),
            ("Insight", "insight"),
            ("Commitment", "commitment"),
        ] {
            let rows = read_rows(
                run,
                kip::request_with(
                    "FIND(?c.id, ?c.name, ?c.attributes) WHERE { ?c CONCEPT {type: :t} } ORDER BY ?c.id ASC LIMIT 128",
                    kip::param("t", ctype),
                ),
            )
            .await?;
            for row in rows {
                let Some(cols) = row.as_array() else { continue };
                let Some(cid) = cols.first().and_then(Value::as_str) else {
                    continue;
                };
                let name = cols.get(1).and_then(Value::as_str).unwrap_or_default();
                let attrs = cols.get(2).cloned().unwrap_or(Value::Null);
                let content = format!("{ctype}: {name} | {attrs}");
                artifacts.push(json!({
                    "artifact_id": cid,
                    "artifact_type": atype,
                    "content": content,
                    "metadata": { "name": name, "attributes": attrs },
                }));
            }
        }

        Ok(artifacts)
    }

    async fn inject_nexus_artifacts(
        &self,
        run: &ActiveRun,
        state: &RunState,
        artifacts: &[Value],
    ) -> Result<Vec<String>, BoxError> {
        let mut injected_ids = Vec::with_capacity(artifacts.len());
        let observed_at = if state.business_time_ms > 0 {
            kip_utc_ms(state.business_time_ms)
        } else {
            "2026-01-01T00:00:00.000Z".to_string()
        };

        for (idx, art) in artifacts.iter().enumerate() {
            let aid = art
                .get("artifact_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("artifact requires non-empty artifact_id")?;
            let atype = art
                .get("artifact_type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("artifact requires non-empty artifact_type")?;
            let content = art
                .get("content")
                .and_then(Value::as_str)
                .ok_or("artifact requires string content")?;

            let safe_key = sanitize_key(&format!("injected_{idx}_{aid}"));
            let digest = anda_cognitive_nexus::content_digest(&json!(content))
                .map_err(|e| format!("artifact digest error: {e}"))?;
            let kml = r#"MUTATE {
                UPSERT CONCEPT ?ins {
                    MATCH { type: "Insight", key: :key }
                    SET FIELDS { name: :name }
                    SET ATTRIBUTES {
                        summary: :summary,
                        task_family: :atype,
                        created_at: :at
                    }
                }
                CREATE EVIDENCE ?ev {
                    SET FIELDS {
                        evidence_class: "external_document",
                        payload: :payload,
                        content_digest: :digest,
                        observed_at: :at
                    }
                }
            }"#;
            let params = Map::from_iter([
                ("key".into(), json!(safe_key)),
                ("name".into(), json!(format!("Injected {atype} ({aid})"))),
                ("atype".into(), json!(atype)),
                ("summary".into(), json!(content)),
                ("payload".into(), json!(content)),
                ("digest".into(), json!(digest)),
                ("at".into(), json!(observed_at)),
            ]);
            let resp = run
                .brain
                .execute_fixture(kip::request_with(kml, params))
                .await?;
            if !kip::succeeded(&resp) {
                return Err(format!(
                    "failed to inject artifact {aid}: {}",
                    kip::error_message(&resp)
                )
                .into());
            }
            injected_ids.push(aid.to_string());
        }
        Ok(injected_ids)
    }

    async fn reap_idle(&self) {
        let cutoff = anda_engine::unix_ms().saturating_sub(self.config.idle.as_millis() as u64);
        let stale: Vec<String> = {
            let runs = self.runs.lock().await;
            runs.iter()
                .filter(|(_, r)| r.touched_ms.load(Ordering::SeqCst) < cutoff)
                .map(|(k, _)| k.clone())
                .collect()
        };
        for key in stale {
            if let Some(run) = self.runs.lock().await.remove(&key) {
                run.closed.store(true, Ordering::SeqCst);
                let _ = run.brain.close().await;
            }
        }
    }

    fn ok_reply(&self, req: &WireEnvelopeRequest, body: Value) -> Value {
        json!({
            "mib": MIB_ENVELOPE_V2,
            "protocol": PROTOCOL_V2,
            "run_id": req.run_id,
            "request_id": req.request_id,
            "status": "ok",
            "body": body,
        })
    }

    fn error_reply(
        &self,
        req: &WireEnvelopeRequest,
        http_code: u16,
        code: &str,
        message: impl ToString,
    ) -> (u16, Value) {
        (
            http_code,
            json!({
                "mib": req.mib.as_deref().unwrap_or(MIB_ENVELOPE_V2),
                "protocol": req.protocol.as_deref().unwrap_or(PROTOCOL_V2),
                "run_id": req.run_id,
                "request_id": req.request_id,
                "status": "error",
                "error": {
                    "code": code,
                    "message": message.to_string(),
                    "retryable": http_code == 503,
                },
            }),
        )
    }
}

pub fn build_http_router(host: Arc<MibMemoryBackendHost>) -> Router {
    Router::new()
        .route(
            &format!("{HTTP_PREFIX_V2}/describe"),
            get(http_describe).post(http_describe_post),
        )
        .route(&format!("{HTTP_PREFIX_V2}/{{operation}}"), post(http_post))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(host)
}

async fn http_describe(State(host): State<Arc<MibMemoryBackendHost>>) -> HttpResponse {
    let req = WireEnvelopeRequest {
        mib: Some(MIB_ENVELOPE_V2.into()),
        protocol: Some(PROTOCOL_V2.into()),
        run_id: None,
        request_id: None,
        operation: "describe".into(),
        virtual_time: None,
        body: empty_object(),
    };
    let (code, payload) = host.dispatch(req, Some("describe")).await;
    (
        StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        AxumJson(payload),
    )
        .into_response()
}

async fn http_describe_post(
    State(host): State<Arc<MibMemoryBackendHost>>,
    AxumJson(req): AxumJson<WireEnvelopeRequest>,
) -> HttpResponse {
    let (code, payload) = host.dispatch(req, Some("describe")).await;
    (
        StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        AxumJson(payload),
    )
        .into_response()
}

async fn http_post(
    State(host): State<Arc<MibMemoryBackendHost>>,
    Path(operation): Path<String>,
    body: axum::body::Bytes,
) -> HttpResponse {
    let req: WireEnvelopeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                AxumJson(json!({
                    "mib": MIB_ENVELOPE_V2,
                    "protocol": PROTOCOL_V2,
                    "status": "error",
                    "error": { "code": "invalid_request", "message": err.to_string() },
                })),
            )
                .into_response();
        }
    };
    let (code, payload) = host.dispatch(req, Some(&operation)).await;
    (
        StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        AxumJson(payload),
    )
        .into_response()
}

pub async fn serve_stdio(host: Arc<MibMemoryBackendHost>) -> Result<(), BoxError> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<WireEnvelopeRequest>(trimmed) {
            Ok(req) => host.dispatch(req, None).await.1,
            Err(err) => json!({
                "mib": MIB_ENVELOPE_V2,
                "protocol": PROTOCOL_V2,
                "status": "error",
                "error": { "code": "invalid_request", "message": err.to_string() },
            }),
        };
        let mut encoded = serde_json::to_vec(&resp)?;
        encoded.push(b'\n');
        stdout.write_all(&encoded).await?;
        stdout.flush().await?;
    }
    Ok(())
}

// --- Helpers ----------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

fn digest_json(val: &impl Serialize) -> String {
    sha256_hex(&serde_json::to_vec(val).unwrap_or_default())
}

fn compute_prompts_digest() -> String {
    digest_json(
        &[
            PromptTarget::Formation,
            PromptTarget::Recall,
            PromptTarget::Maintenance,
        ]
        .map(|p| (mode_reference(p), active_prompt(p).to_string())),
    )
}

fn is_concept_id(s: &str) -> bool {
    s.strip_prefix("C-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn sanitize_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    if out.is_empty() || !out.as_bytes()[0].is_ascii_alphabetic() {
        format!("k_{out}")
    } else {
        out
    }
}

/// The rows of one read. MIB voids a run whose backend fails, so a failed read
/// is an error: an empty answer would be scored as something the Brain forgot.
async fn read_rows(run: &ActiveRun, request: KipRequest) -> Result<Vec<Value>, BoxError> {
    let response = run.brain.execute_fixture(request).await?;
    if !kip::succeeded(&response) {
        return Err(kip::error_message(&response).into());
    }
    Ok(kip::ok_result(&response)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Everything a Space holds, as one Capsule.
const EXPORT_SPACE: &str = r#"EXPORT CAPSULE ?x WHERE {
    ?x CONCEPT {}
    UNION { ?x PROPOSITION (?s, ?pred, ?o) }
    UNION { ?x ASSERTION {} }
    UNION { ?x EVIDENCE {} }
    UNION { ?x ACTIVITY {} }
} WITH { closure: "referential", provenance_depth: 5 }"#;

/// Points every speaker in `capsule` at a Person this Space holds under the same
/// key.
///
/// A `key` is Space-local, so an import leaves it behind, while the host finds a
/// speaker by exactly that key: the next observation would create a second
/// Person beside the restored one and divide its facts between them. An import
/// does follow a canonical identity, so the keyed Person is bound to one first.
async fn rebind_speakers(run: &ActiveRun, capsule: &mut Capsule) -> Result<(), BoxError> {
    for record in &mut capsule.payload.records.0 {
        if !is_person(record)
            || record["merged_into"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        {
            continue;
        }
        let Some(key) = record["key"].as_str().filter(|key| !key.is_empty()) else {
            continue;
        };
        let canonical_id = match record["canonical_id"].as_str() {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => format!("mib:person:{key}"),
        };
        let mut params = kip::param("key", key);
        params.insert("canonical_id".into(), json!(canonical_id));
        params.insert("name".into(), json!(record["name"].as_str().unwrap_or(key)));
        // The import writes nothing for a record it resolves, so what the
        // Person says about itself travels here.
        let mut attributes = Vec::new();
        for (name, value) in record["attributes"].as_object().into_iter().flatten() {
            let slot = format!("attribute_{}", attributes.len());
            attributes.push(format!("{}: :{slot}", kip::string_literal(name)));
            params.insert(slot, value.clone());
        }
        let response = run
            .brain
            .execute_fixture(kip::request_with(
                format!(
                    r#"UPSERT CONCEPT ?person {{
                        MATCH {{type: "Person", key: :key}}
                        SET FIELDS {{name: :name, canonical_id: :canonical_id}}
                        SET ATTRIBUTES {{{}}}
                    }}"#,
                    attributes.join(", ")
                ),
                params,
            ))
            .await?;
        if !kip::succeeded(&response) {
            return Err(
                format!("speaker restore failed: {}", kip::error_message(&response)).into(),
            );
        }
        record["canonical_id"] = json!(canonical_id);
    }
    capsule.integrity.content_digest =
        payload_digest(&capsule.payload).map_err(|e| format!("capsule redigest failed: {e}"))?;
    Ok(())
}

fn is_person(record: &Value) -> bool {
    record["schema_ref"]
        .as_str()
        .is_some_and(|schema_ref| schema_ref.rsplit('/').next() == Some("Person"))
}

fn observation_role(kind: &str) -> &'static str {
    match kind {
        "conversation" | "agent_message" | "assistant_emission" | "action" => "assistant",
        "tool_result" => "tool",
        _ => "user",
    }
}

fn kip_utc_ms(now_ms: u64) -> String {
    let raw = kip::timestamp(now_ms);
    kip::source_timestamp(&raw).unwrap_or_else(|_| {
        jiff::Timestamp::from_millisecond(now_ms as i64)
            .map(|t| format!("{t:.3}"))
            .unwrap_or(raw)
    })
}

fn build_pending_obs(obs: &MibObservation, fallback_ms: u64) -> PendingObs {
    let ts_ms = obs
        .virtual_time
        .as_deref()
        .and_then(|t| parse_optional_time_ms(Some(t)).ok())
        .unwrap_or(fallback_ms);
    let ts_iso = (ts_ms > 0).then(|| kip_utc_ms(ts_ms));

    let actor_id = obs
        .actor
        .as_ref()
        .and_then(|a| a.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let actor_name = obs
        .actor
        .as_ref()
        .and_then(|a| a.get("display_name").or_else(|| a.get("name")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut header = vec![
        format!("observation_id={}", obs.observation_id),
        format!("type={}", obs.kind),
    ];
    if let Some(ref iso) = ts_iso {
        header.push(format!("virtual_time={iso}"));
    }
    if let Some(id) = actor_id {
        header.push(format!("actor_id={id}"));
    }
    if let Some(name) = actor_name {
        header.push(format!("actor_name={name}"));
    }
    if let Some(ref tool) = obs.tool {
        header.push(format!("tool={tool}"));
    }
    if let Some(ref tcid) = obs.tool_call_id {
        header.push(format!("tool_call_id={tcid}"));
    }

    let mut body_parts = Vec::new();
    if let Some(ref c) = obs.content
        && !c.trim().is_empty()
    {
        body_parts.push(c.trim().to_string());
    }
    if let Some(ref p) = obs.payload
        && !p.is_null()
    {
        body_parts.push(format!(
            "payload={}",
            serde_json::to_string(p).unwrap_or_default()
        ));
    }

    let formatted = if body_parts.is_empty() {
        format!("[{}]", header.join(" | "))
    } else {
        format!("[{}] {}", header.join(" | "), body_parts.join(" | "))
    };

    let counterparty = actor_id
        .filter(|id| {
            *id != SELF_USER_ID.to_text()
                && *id != "$self"
                && !matches!(
                    id.to_ascii_lowercase().as_str(),
                    "assistant" | "system" | "tool"
                )
        })
        .map(sanitize_key);

    PendingObs {
        formatted,
        role: observation_role(&obs.kind),
        counterparty,
        timestamp_iso: ts_iso,
    }
}

fn should_flush_immediately(obs: &MibObservation, _has_open_commitments: bool) -> bool {
    // Every read, attention poll, maintenance cycle, session boundary, and state/artifact
    // export explicitly flushes pending observations first; only proactive environment_event
    // observations consume `observe`'s inline `attention_candidates`.
    obs.kind == "environment_event"
}

fn significant_token_overlap(a: &str, b: &str) -> usize {
    const STOP: &[&str] = &[
        "the", "and", "for", "that", "this", "with", "from", "when", "then", "ask", "about",
        "remind", "reminder", "please", "will", "have", "has", "been", "are", "was", "were",
    ];
    let tokenize = |s: &str| -> BTreeSet<String> {
        s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|w| w.len() >= 3 && !STOP.contains(w))
            .map(str::to_string)
            .collect()
    };
    let ta = tokenize(a);
    let tb = tokenize(b);
    ta.intersection(&tb).count()
}

fn extract_obs_ref(attrs: &Value, summary: &str) -> Option<String> {
    for key in [
        "commitment_ref",
        "observation_id",
        "source_observation_id",
        "event_ref",
    ] {
        if let Some(s) = attrs
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    find_obs_id_token(&attrs.to_string()).or_else(|| find_obs_id_token(summary))
}

fn find_obs_id_token(text: &str) -> Option<String> {
    for tok in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-') {
        if tok.starts_with("obs_") && tok.len() >= 6 {
            return Some(tok.to_string());
        }
    }
    None
}

fn resolve_endpoint_label(
    ep: &Value,
    concepts: &HashMap<String, Value>,
) -> (String, Option<String>) {
    if let Some(cid) = ep["id"].as_str() {
        let label = concepts
            .get(cid)
            .and_then(|c| c["name"].as_str().or_else(|| c["key"].as_str()))
            .filter(|s| !s.is_empty())
            .unwrap_or(cid)
            .to_string();
        return (label, Some(cid.to_string()));
    }
    if let Some(lit) = ep.get("value").or_else(|| ep.get("literal")) {
        let s = match lit {
            Value::String(st) => st.clone(),
            other => other.to_string(),
        };
        return (s, None);
    }
    if let Some(s) = ep.as_str() {
        let cid = s.starts_with("C-").then(|| s.to_string());
        let label = cid
            .as_deref()
            .and_then(|id| concepts.get(id))
            .and_then(|c| c["name"].as_str().or_else(|| c["key"].as_str()))
            .unwrap_or(s)
            .to_string();
        return (label, cid);
    }
    (ep.to_string(), None)
}

fn has_procedural_experience_attrs(attrs: &Value) -> bool {
    [
        "avoid",
        "lesson",
        "lessons",
        "failure_modes",
        "preconditions",
        "recovery",
        "counterexamples",
        "outcome_summary",
    ]
    .iter()
    .any(|key| match attrs.get(*key) {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        _ => false,
    })
}

fn format_experience_step(index: usize, name: &str, attrs: &Value) -> (String, Value) {
    let step_kind = attrs["step_kind"].as_str().unwrap_or("step");
    let action = attrs["summary"]
        .as_str()
        .or_else(|| attrs["action"].as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(name);
    let tool = attrs["tool"].as_str().filter(|s| !s.trim().is_empty());
    let result_status = attrs["result_status"]
        .as_str()
        .filter(|s| !s.trim().is_empty());
    let feedback = attrs["actual_observation"]
        .as_str()
        .or_else(|| attrs["feedback"].as_str())
        .or_else(|| attrs["outcome"].as_str())
        .or_else(|| attrs["error"].as_str())
        .filter(|s| !s.trim().is_empty());
    let expected = attrs["expected_observation"]
        .as_str()
        .filter(|s| !s.trim().is_empty());
    let decision = attrs["decision_summary"]
        .as_str()
        .filter(|s| !s.trim().is_empty());

    let mut details = Vec::new();
    if let Some(t) = tool {
        details.push(format!("tool={t}"));
    }
    if let Some(st) = result_status {
        details.push(format!("result={st}"));
    }
    if let Some(fb) = feedback
        && !action.contains(fb)
    {
        details.push(format!("feedback={fb}"));
    }
    if let Some(exp) = expected {
        details.push(format!("expected={exp}"));
    }
    if let Some(dec) = decision {
        details.push(format!("rationale={dec}"));
    }
    if let Some(map) = attrs.as_object() {
        for (k, v) in map {
            if matches!(
                k.as_str(),
                "step_kind"
                    | "summary"
                    | "action"
                    | "tool"
                    | "result_status"
                    | "actual_observation"
                    | "feedback"
                    | "outcome"
                    | "error"
                    | "expected_observation"
                    | "decision_summary"
                    | "timestamp"
            ) || v.is_null()
            {
                continue;
            }
            let val_str = match v {
                Value::String(s) if !s.trim().is_empty() => s.trim().to_string(),
                Value::String(_) => continue,
                Value::Array(a) if a.is_empty() => continue,
                Value::Object(o) if o.is_empty() => continue,
                other => other.to_string(),
            };
            details.push(format!("{k}={val_str}"));
        }
    }

    let line = if details.is_empty() {
        format!("{index}.[{step_kind}] {action}")
    } else {
        format!("{index}.[{step_kind}] {action} ({})", details.join(", "))
    };
    let meta = json!({
        "index": index,
        "step_kind": step_kind,
        "action": action,
        "tool": tool,
        "result_status": result_status,
        "feedback": feedback,
        "expected_observation": expected,
        "decision_summary": decision,
        "attributes": attrs,
    });
    (line, meta)
}

fn compact_json_attrs(attrs: &Value, max_chars: usize) -> String {
    let Some(map) = attrs.as_object() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for (k, v) in map {
        if matches!(
            k.as_str(),
            "summary" | "goal" | "status" | "outcome_status" | "insight_class" | "event_class"
        ) || v.is_null()
        {
            continue;
        }
        let val_str = match v {
            Value::String(s) if !s.trim().is_empty() => s.trim().to_string(),
            Value::String(_) => continue,
            Value::Array(a) if a.is_empty() => continue,
            Value::Object(o) if o.is_empty() => continue,
            other => other.to_string(),
        };
        parts.push(format!("{k}={val_str}"));
    }
    let joined = parts.join(", ");
    joined.chars().take(max_chars).collect()
}

fn query_match_tokens(query: &str) -> BTreeSet<String> {
    const STOP: &[&str] = &[
        "what",
        "which",
        "when",
        "where",
        "who",
        "whom",
        "whose",
        "why",
        "how",
        "does",
        "did",
        "was",
        "were",
        "are",
        "can",
        "could",
        "would",
        "should",
        "will",
        "the",
        "and",
        "for",
        "with",
        "from",
        "that",
        "this",
        "into",
        "about",
        "have",
        "has",
        "had",
        "please",
        "tell",
        "give",
        "current",
        "currently",
    ];
    let lower = query.to_lowercase();
    let mut out = BTreeSet::new();
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-') {
        if tok.len() >= 2 && !STOP.contains(&tok) {
            out.insert(tok.to_string());
            if tok.contains('-') || tok.contains('_') {
                for sub in tok.split(['-', '_']) {
                    if sub.len() >= 3 && !STOP.contains(&sub) {
                        out.insert(sub.to_string());
                    }
                }
            }
        }
    }
    for ch in query.chars() {
        if is_cjk_like(ch) {
            out.insert(ch.to_string());
        }
    }
    out
}

fn score_query_overlap(q_tokens: &BTreeSet<String>, text: &str) -> usize {
    if q_tokens.is_empty() {
        return 0;
    }
    let hay = text.to_lowercase();
    q_tokens
        .iter()
        .filter(|tok| hay.contains(tok.as_str()))
        .count()
}

fn extract_evidence_inline_text(el: &Value) -> String {
    match &el["payload"]["inline"] {
        Value::String(s) => s.trim().to_string(),
        Value::Object(map) => {
            if let Some(s) = map
                .get("text")
                .or_else(|| map.get("content"))
                .and_then(Value::as_str)
            {
                return s.trim().to_string();
            }
            if let Some(arr) = map.get("content").and_then(Value::as_array) {
                let texts: Vec<&str> = arr
                    .iter()
                    .filter_map(|item| {
                        item.as_str()
                            .or_else(|| item.get("text").and_then(Value::as_str))
                    })
                    .collect();
                if !texts.is_empty() {
                    return texts.join(" ").trim().to_string();
                }
            }
            serde_json::to_string(map).unwrap_or_default()
        }
        Value::Array(arr) => serde_json::to_string(arr).unwrap_or_default(),
        _ => String::new(),
    }
}

fn render_expanded_element(el: &Value) -> Option<(String, String)> {
    if el["_system"]["state"] == "purged" || el["lifecycle"]["status"] == "retracted" {
        return None;
    }
    let id = el["id"].as_str()?.to_string();
    let kind = el["kind"].as_str().unwrap_or("element");
    let rendered = match kind {
        "concept" => format!(
            "[concept {}] name={} type={} attributes={}",
            id,
            el["name"].as_str().unwrap_or(""),
            el["schema_ref"].as_str().unwrap_or(""),
            el["attributes"]
        ),
        "proposition" => format!(
            "[proposition {}] ({} · {} · {})",
            id,
            el["subject"],
            el["predicate_ref"].as_str().unwrap_or(""),
            el["object"]
        ),
        "assertion" => format!(
            "[assertion {}] prop={} stance={} mode={} by={} at={} valid={} status={}",
            id,
            el["proposition"],
            el["stance"].as_str().unwrap_or(""),
            el["mode"].as_str().unwrap_or(""),
            el["asserted_by"],
            el["asserted_at"].as_str().unwrap_or(""),
            el["valid_time"],
            el["lifecycle"]["status"].as_str().unwrap_or("active")
        ),
        "evidence" => {
            let txt = extract_evidence_inline_text(el);
            if txt.is_empty() {
                return None;
            }
            format!(
                "[evidence {}] observed_at={} content={}",
                id,
                el["observed_at"].as_str().unwrap_or(""),
                txt
            )
        }
        _ => return None,
    };
    Some((id, rendered))
}

fn parse_read_limits(body: &Value) -> Result<(usize, Option<usize>), (u16, &'static str, String)> {
    let limit_chars = match body.get("limit_chars") {
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_LIMIT_CHARS).contains(n))
            .ok_or_else(|| {
                (
                    400,
                    "invalid_request",
                    "limit_chars must be a positive integer".into(),
                )
            })? as usize,
        None => DEFAULT_LIMIT_CHARS,
    };
    let limit_tokens = match body.get("limit_tokens") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_u64().filter(|&n| n >= 1).ok_or_else(|| {
                (
                    400,
                    "invalid_request",
                    "limit_tokens must be a positive integer".into(),
                )
            })? as usize;
            let tok = body
                .get("tokenizer")
                .and_then(Value::as_str)
                .unwrap_or("o200k_base");
            if tok != "o200k_base" && recall_budget::canonical_tokenizer(tok).is_none() {
                return Err((
                    400,
                    "invalid_request",
                    format!("unsupported tokenizer {tok:?}"),
                ));
            }
            Some(n)
        }
    };
    Ok((limit_chars, limit_tokens))
}

fn is_cjk_like(ch: char) -> bool {
    let cp = ch as u32;
    (0x3400..=0x4DBF).contains(&cp)
        || (0x4E00..=0x9FFF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0x3040..=0x30FF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
}

/// Upper-bound token counter covering BOTH exact `o200k_base@tiktoken-rs-0.12`
/// and MIB's zero-dependency `o200k_base@mib-ref-v1` reference estimator so
/// returned items strictly obey `limit_tokens` regardless of whether the host
/// Python venv has `tiktoken` installed.
pub fn mib_safe_o200k_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let exact = recall_budget::count(text).unwrap_or_else(|_| text.len().div_ceil(3));
    let mut ref_est = 0usize;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        // Contraction `'(?:[sSdDmMtT]|ll|ve|re)`
        if ch == '\'' && i + 1 < chars.len() {
            let c1 = chars[i + 1];
            if matches!(c1, 's' | 'S' | 'd' | 'D' | 'm' | 'M' | 't' | 'T') {
                ref_est += 1;
                i += 2;
                continue;
            }
            if i + 2 < chars.len() {
                let pair = (chars[i + 1], chars[i + 2]);
                if matches!(pair, ('l', 'l') | ('v', 'e') | ('r', 'e')) {
                    ref_est += 1;
                    i += 3;
                    continue;
                }
            }
        }
        // Optional leading space + ASCII word
        if (ch == ' ' && i + 1 < chars.len() && chars[i + 1].is_ascii_alphabetic())
            || ch.is_ascii_alphabetic()
        {
            if ch == ' ' {
                i += 1;
            }
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let n = i - start;
            ref_est += if n <= 6 { 1 } else { 1 + (n - 6).div_ceil(4) };
            continue;
        }
        // 1..3 ASCII digits
        if ch.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() && (i - start) < 3 {
                i += 1;
            }
            ref_est += 1;
            continue;
        }
        // Single CJK / Kana / Hangul character
        if is_cjk_like(ch) {
            ref_est += 1;
            i += 1;
            continue;
        }
        // Optional leading space + punctuation/symbol run
        if ch == ' '
            && i + 1 < chars.len()
            && !chars[i + 1].is_whitespace()
            && !chars[i + 1].is_ascii_alphanumeric()
            && !is_cjk_like(chars[i + 1])
        {
            let mut byte_len = 1usize;
            i += 1;
            while i < chars.len()
                && !chars[i].is_whitespace()
                && !chars[i].is_ascii_alphanumeric()
                && !is_cjk_like(chars[i])
            {
                byte_len += chars[i].len_utf8();
                i += 1;
            }
            ref_est += byte_len.div_ceil(2).max(1);
            continue;
        }
        // Whitespace run matching Python `\s+(?!\S)|\s+`:
        // When a whitespace run of length >= 2 precedes non-whitespace (`\S`),
        // `\s+(?!\S)` consumes the first `run_len - 1` chars and leaves the
        // final whitespace char for the next token (merging as ` ?...` if `' '`
        // precedes an ASCII word or symbol run, or emitting 1 `|\s+` token otherwise).
        if ch.is_whitespace() {
            let start = i;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            let run_len = i - start;
            if run_len >= 2 && i < chars.len() {
                ref_est += (run_len - 1).div_ceil(4).max(1);
                i -= 1;
            } else {
                ref_est += run_len.div_ceil(4).max(1);
            }
            continue;
        }
        // Punctuation / symbol / non-ASCII run
        let mut byte_len = 0usize;
        while i < chars.len()
            && !chars[i].is_whitespace()
            && !chars[i].is_ascii_alphanumeric()
            && !is_cjk_like(chars[i])
        {
            byte_len += chars[i].len_utf8();
            i += 1;
        }
        ref_est += byte_len.div_ceil(2).max(1);
    }
    exact.max(ref_est)
}

pub fn clip_items_to_budget(
    items: &[(String, String)],
    limit_chars: usize,
    limit_tokens: Option<usize>,
) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut used_chars = 0usize;
    let mut used_tokens = 0usize;
    let mut truncated = false;
    let safe_limit_tokens = limit_tokens.map(|lt| if lt > 2 { lt - 1 } else { lt });

    for (id, content) in items {
        if id.is_empty() || content.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let char_len = content.chars().count();
        let tok_len = if safe_limit_tokens.is_some() {
            mib_safe_o200k_tokens(content)
        } else {
            0
        };
        let fits_chars = used_chars + char_len <= limit_chars;
        let fits_toks = safe_limit_tokens.is_none_or(|lt| used_tokens + tok_len <= lt);
        if fits_chars && fits_toks {
            out.push(json!({ "id": id, "content": content }));
            used_chars += char_len;
            used_tokens += tok_len;
        } else if out.is_empty() {
            // Trim the first item cleanly so a tight budget still gets bounded context.
            if let Some(trimmed) = trim_to_budget(content, limit_chars, safe_limit_tokens) {
                let tc = trimmed.chars().count();
                let tt = if safe_limit_tokens.is_some() {
                    mib_safe_o200k_tokens(&trimmed)
                } else {
                    0
                };
                out.push(json!({ "id": id, "content": trimmed }));
                used_chars += tc;
                used_tokens += tt;
            }
            truncated = true;
        } else {
            truncated = true;
        }
    }
    (out, truncated)
}

fn trim_to_budget(text: &str, max_chars: usize, max_tokens: Option<usize>) -> Option<String> {
    if max_chars < 4 || max_tokens == Some(0) {
        return None;
    }
    let mut candidate: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    while !candidate.is_empty() {
        let with_ellipsis = format!("{candidate}...");
        let c_ok = with_ellipsis.chars().count() <= max_chars;
        let t_ok = max_tokens.is_none_or(|lt| mib_safe_o200k_tokens(&with_ellipsis) <= lt);
        if c_ok && t_ok {
            return Some(with_ellipsis);
        }
        let next_len = (candidate.chars().count() * 3) / 4;
        if next_len == 0 {
            break;
        }
        candidate = candidate.chars().take(next_len).collect();
    }
    None
}

pub fn parse_optional_time_ms(value: Option<&str>) -> Result<u64, BoxError> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(0);
    };
    let ts: jiff::Timestamp = raw
        .parse()
        .map_err(|e| format!("expected RFC 3339 timestamp ({raw:?}): {e}"))?;
    if ts < jiff::Timestamp::UNIX_EPOCH {
        return Err("virtual_time before UNIX_EPOCH is unsupported".into());
    }
    Ok(ts.as_millisecond() as u64)
}

fn strip_optional_record_fields(rec: &mut Value, externalize_evidence: bool) {
    let is_person = is_person(rec);
    let Some(obj) = rec.as_object_mut() else {
        return;
    };
    // Compact `_system` and `space_id` to their schema-required minimum (`merge.rs` stamps
    // fresh destination `space_id` and `_system.origin` on import per §27 / §41.2).
    if obj.get("space_id").is_some() {
        obj.insert("space_id".into(), Value::String("s".into()));
    }
    if let Some(sys) = obj.get_mut("_system").and_then(Value::as_object_mut) {
        sys.retain(|k, _| matches!(k.as_str(), "version" | "state" | "origin"));
        sys.insert(
            "origin".into(),
            json!({ "principal_id": "s", "channel": "c" }),
        );
    }
    obj.remove("governance");
    obj.remove("retention");
    obj.remove("facets");
    // `rebind_speakers` needs a Person's key. Formation finds everything else
    // by searching.
    if !is_person {
        obj.remove("key");
    }
    obj.remove("aliases");
    obj.remove("canonical_id");
    if obj
        .get("merged_into")
        .is_some_and(|v| v.is_null() || v.as_str() == Some(""))
    {
        obj.remove("merged_into");
    }
    if obj
        .get("structural")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
    {
        obj.remove("structural");
    }
    if obj
        .get("attributes")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
    {
        obj.remove("attributes");
    }
    if obj
        .get("context_refs")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        obj.remove("context_refs");
    }
    if obj.get("kind").and_then(Value::as_str) == Some("concept") {
        let type_local = obj
            .get("schema_ref")
            .and_then(Value::as_str)
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("");
        let has_summary = obj
            .get("attributes")
            .and_then(|a| a.get("summary").or_else(|| a.get("goal")))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if matches!(type_local, "Commitment" | "Insight" | "WorkingState") && has_summary {
            obj.remove("name");
        }
    }
    if obj.get("kind").and_then(Value::as_str) == Some("assertion") {
        if obj
            .get("valid_time")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        {
            obj.remove("valid_time");
        }
        if obj
            .get("evidence")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            obj.remove("evidence");
        }
        if let Some(lc) = obj.get_mut("lifecycle").and_then(Value::as_object_mut) {
            lc.retain(|k, v| {
                if k == "status" {
                    return true;
                }
                match v {
                    Value::Null => false,
                    Value::Array(a) => !a.is_empty(),
                    _ => true,
                }
            });
        }
    }
    if externalize_evidence && obj.get("kind").and_then(Value::as_str) == Some("evidence") {
        obj.insert(
            "payload".into(),
            json!({
                "mode": "external",
                "content_ref": "e",
            }),
        );
        obj.remove("media_type");
        obj.remove("source");
        obj.remove("generated_by");
        obj.remove("lifecycle");
    }
}

fn is_local_element_id(s: &str) -> bool {
    matches!(s.as_bytes().first(), Some(b'C' | b'P' | b'A' | b'E' | b'X'))
        && s.get(1..2) == Some("-")
        && s.get(2..)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn local_ref_id(v: &Value) -> Option<&str> {
    v.get("id")
        .and_then(Value::as_str)
        .or_else(|| v.as_str())
        .filter(|s| is_local_element_id(s))
}

/// Non-droppable structural dependencies of a record: if any target here is absent
/// from the Capsule, the record itself cannot be imported into `anda_cognitive_nexus`.
fn required_local_deps(rec: &Value) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    match rec.get("kind").and_then(Value::as_str).unwrap_or("") {
        "concept" => {
            if rec["_system"]["state"].as_str() == Some("merged")
                && let Some(id) = rec.get("merged_into").and_then(local_ref_id)
            {
                refs.insert(id.to_string());
            }
        }
        "proposition" => {
            for field in ["subject", "object"] {
                if let Some(id) = rec.get(field).and_then(local_ref_id) {
                    refs.insert(id.to_string());
                }
            }
        }
        "assertion" => {
            for field in ["proposition", "asserted_by"] {
                if let Some(id) = rec.get(field).and_then(local_ref_id) {
                    refs.insert(id.to_string());
                }
            }
        }
        _ => {}
    }
    refs
}

/// Optional companion targets worth pulling into a Tier-2 seed closure when available
/// in `by_id` (such as a `Skill`'s `current_revision` `SkillRevision` or a Concept's
/// `merged_into` target), without failing closure if the target was already pruned.
fn preferred_companion_deps(rec: &Value, by_id: &BTreeMap<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if rec.get("kind").and_then(Value::as_str) == Some("concept") {
        if let Some(id) = rec.get("merged_into").and_then(local_ref_id)
            && by_id.contains_key(id)
        {
            out.push(id.to_string());
        }
        if let Some(st) = rec.get("structural").and_then(Value::as_object) {
            for (field, arr) in st {
                if (field.ends_with("/current_revision") || field.ends_with("/has_step"))
                    && let Some(items) = arr.as_array()
                {
                    for item in items {
                        if let Some(id) = local_ref_id(item)
                            && by_id.contains_key(id)
                        {
                            out.push(id.to_string());
                        }
                    }
                }
            }
        }
    }
    out
}

/// Closes a selected record set by iteratively dropping any record missing a required
/// endpoint/proposition/assertor and pruning all optional edges (`structural`,
/// `context_refs`, `evidence`, `lifecycle.{supersedes,superseded_by,corrects,corrected_by}`,
/// `source`, `generated_by`, `merged_into`) to surviving element IDs.
fn prune_records_to_closed_set(mut selected: Vec<Value>) -> Vec<Value> {
    loop {
        let present: BTreeSet<String> = selected
            .iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let before = selected.len();
        selected.retain(|r| {
            required_local_deps(r)
                .into_iter()
                .all(|dep| present.contains(&dep))
        });
        if selected.len() == before {
            break;
        }
    }

    let present: BTreeSet<String> = selected
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();

    for rec in &mut selected {
        let Some(obj) = rec.as_object_mut() else {
            continue;
        };
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if let Some(merged_val) = obj.get("merged_into").cloned() {
            match local_ref_id(&merged_val) {
                Some(id) if present.contains(id) => {
                    obj.insert("merged_into".into(), json!({ "id": id }));
                }
                _ => {
                    obj.remove("merged_into");
                }
            }
        }

        if let Some(st) = obj.get_mut("structural").and_then(Value::as_object_mut) {
            for arr in st.values_mut() {
                if let Some(list) = arr.as_array_mut() {
                    list.retain(|item| local_ref_id(item).is_none_or(|id| present.contains(id)));
                }
            }
            st.retain(|_, v| v.as_array().is_some_and(|a| !a.is_empty()));
            if st.is_empty() {
                obj.remove("structural");
            }
        }

        for arr_field in [
            "evidence",
            "context_refs",
            "source",
            "inputs",
            "outputs",
            "associated_actors",
        ] {
            let mut drop_field = false;
            if let Some(list) = obj.get_mut(arr_field).and_then(Value::as_array_mut) {
                list.retain(|item| local_ref_id(item).is_none_or(|id| present.contains(id)));
                if list.is_empty()
                    && !(kind == "activity" && matches!(arr_field, "inputs" | "outputs"))
                {
                    drop_field = true;
                }
            }
            if drop_field {
                obj.remove(arr_field);
            }
        }

        if obj
            .get("generated_by")
            .and_then(local_ref_id)
            .is_some_and(|id| !present.contains(id))
        {
            obj.remove("generated_by");
        }

        if let Some(lc) = obj.get_mut("lifecycle").and_then(Value::as_object_mut) {
            for lc_field in ["supersedes", "superseded_by", "corrects", "corrected_by"] {
                let mut drop_lc = false;
                if let Some(list) = lc.get_mut(lc_field).and_then(Value::as_array_mut) {
                    let rewritten: Vec<Value> = list
                        .iter()
                        .filter_map(|item| match local_ref_id(item) {
                            Some(id) if present.contains(id) => Some(json!({ "id": id })),
                            Some(_) => None,
                            None => Some(item.clone()),
                        })
                        .collect();
                    if rewritten.is_empty() {
                        drop_lc = true;
                    } else {
                        *list = rewritten;
                    }
                }
                if drop_lc {
                    lc.remove(lc_field);
                }
            }
        }
    }

    selected
}

/// Projects a `KIP-Cognitive-Capsule` into a budget-bounded `closure: "selective"`
/// semantic Capsule when the raw referential export exceeds `max_bytes` or `max_tokens`.
pub fn compact_capsule_for_persisted_state(
    mut capsule: Capsule,
    max_bytes: usize,
    max_tokens: usize,
) -> Result<Capsule, BoxError> {
    let fits = |cap: &Capsule| -> Result<bool, BoxError> {
        let s = serde_json::to_string(cap)?;
        Ok(s.len() <= max_bytes && mib_safe_o200k_tokens(&s) <= max_tokens)
    };
    if fits(&capsule)? {
        return Ok(capsule);
    }

    // Tier 1: Drop Activity, purged/invalidated records, and internal memory_scope handles;
    // strip optional view metadata and externalize inline Evidence payloads.
    capsule.payload.manifest.closure = "selective".into();

    let mut cleaned: Vec<Value> = Vec::new();
    for mut rec in std::mem::take(&mut capsule.payload.records.0) {
        let kind = rec.get("kind").and_then(Value::as_str).unwrap_or_default();
        let purged = rec["_system"]["state"].as_str() == Some("purged");
        let invalidated =
            rec["_system"]["recording_validity"]["status"].as_str() == Some("invalidated");
        let scope_handle = kind == "concept"
            && (rec["attributes"]["event_class"].as_str() == Some("memory_scope")
                || rec["schema_ref"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("/SleepTask")));
        if kind == "activity" || purged || invalidated || scope_handle {
            continue;
        }
        strip_optional_record_fields(&mut rec, true);
        cleaned.push(rec);
    }

    let rebuild = |base: &Capsule,
                   selected: Vec<Value>,
                   compact_draft_defs: bool|
     -> Result<Capsule, BoxError> {
        let closed_selected = prune_records_to_closed_set(selected);
        let present: BTreeSet<String> = closed_selected
            .iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let draft_prefix = format!("{DRAFT_PACKAGE_REF}/");
        let mut referenced_draft_refs: BTreeSet<String> = BTreeSet::new();
        for rec in &closed_selected {
            for field in ["schema_ref", "predicate_ref"] {
                if let Some(sym_ref) = rec.get(field).and_then(Value::as_str)
                    && sym_ref.starts_with(&draft_prefix)
                {
                    referenced_draft_refs.insert(sym_ref.to_string());
                }
            }
            for map_field in ["structural", "facets"] {
                if let Some(map) = rec.get(map_field).and_then(Value::as_object) {
                    for key in map.keys() {
                        if key.starts_with(&draft_prefix) {
                            referenced_draft_refs.insert(key.clone());
                        }
                    }
                }
            }
        }
        let mut handling = base.payload.handling.clone();
        // `strip_optional_record_fields` stripped record-level `governance`, so
        // non-standard `anda/source_control` lineage maps are unused dead weight
        // under the strict 1200-token persisted_state budget.
        handling.extra.remove("anda/source_control");
        if let Some(defs) = handling
            .extra
            .get(DRAFT_HANDLING_KEY)
            .and_then(Value::as_array)
            .cloned()
        {
            let retained: Vec<Value> = defs
                .into_iter()
                .filter_map(|mut def| {
                    let sym_ref = def.get("ref").and_then(Value::as_str)?;
                    if !referenced_draft_refs.contains(sym_ref) {
                        return None;
                    }
                    if compact_draft_defs {
                        // `restore_cognitive_capsule` step 2 automatically re-DEFINES
                        // plain non-functional draft symbols directly from `records`;
                        // under tight selective budgets, keep only semantic predicate
                        // modifiers (`functional: true` / `functional_by`) in compact form.
                        let is_functional = def.get("functional").and_then(Value::as_bool)
                            == Some(true)
                            || def
                                .get("functional_by")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty());
                        if !is_functional {
                            return None;
                        }
                        if let Some(obj) = def.as_object_mut() {
                            obj.remove("description");
                        }
                    }
                    Some(def)
                })
                .collect();
            if retained.is_empty() {
                handling.extra.remove(DRAFT_HANDLING_KEY);
            } else {
                handling
                    .extra
                    .insert(DRAFT_HANDLING_KEY.into(), Value::Array(retained));
            }
        }
        let roots: Vec<String> = present.into_iter().take(1).collect();
        let payload = CapsulePayload {
            manifest: CapsuleManifest {
                kind: CapsuleKind::Snapshot,
                roots,
                base_seq: None,
                target_seq: None,
                closure: "selective".into(),
            },
            source: CapsuleSource {
                space_ref: Some("s".into()),
                snapshot_seq: base.payload.source.snapshot_seq,
            },
            schema: vec![],
            records: CapsuleRecords(closed_selected),
            changes: None,
            external_refs: vec![],
            blobs: BTreeMap::new(),
            handling,
        };
        let digest = payload_digest(&payload)
            .map_err(|e| format!("compact capsule redigest failed: {e}"))?;
        Ok(Capsule::new(
            payload,
            CapsuleIntegrity {
                digest_profile: "kip-jcs-safe-v1".into(),
                content_digest: digest,
                proofs: vec![],
                covers: None,
            },
        ))
    };

    let cited_evidence: BTreeSet<String> = cleaned
        .iter()
        .filter(|r| r.get("kind").and_then(Value::as_str) == Some("assertion"))
        .flat_map(|r| {
            r.get("evidence")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|e| local_ref_id(e).map(str::to_string))
        })
        .collect();
    cleaned.retain(|r| {
        if r.get("kind").and_then(Value::as_str) == Some("evidence") {
            return r
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| cited_evidence.contains(id));
        }
        true
    });

    let tier1 = rebuild(&capsule, cleaned.clone(), false)?;
    if fits(&tier1)? {
        return Ok(tier1);
    }
    let tier1_compact = rebuild(&capsule, cleaned.clone(), true)?;
    if fits(&tier1_compact)? {
        return Ok(tier1_compact);
    }

    // Tier 2: When even externalized Evidence stubs push the Capsule past `max_tokens` / `max_bytes`,
    // omit optional `evidence` citations and standalone `Evidence` wrappers so high-value active
    // Commitments, Skills, Insights, and Concept-Proposition-Assertion triples pack densely within budget.
    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    for mut r in cleaned {
        let id = r
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if r.get("kind").and_then(Value::as_str) == Some("evidence") {
            continue;
        }
        if r.get("kind").and_then(Value::as_str) == Some("assertion")
            && let Some(obj) = r.as_object_mut()
        {
            obj.remove("evidence");
            if let Some(lc) = obj.get_mut("lifecycle").and_then(Value::as_object_mut) {
                lc.remove("supersedes");
                lc.remove("superseded_by");
            }
        }
        if !id.is_empty() {
            by_id.insert(id, r);
        }
    }

    let mut seeds: Vec<(u8, u64, String)> = Vec::new();
    for (id, r) in &by_id {
        let kind = r.get("kind").and_then(Value::as_str).unwrap_or("");
        let prio = match kind {
            "concept" => {
                let tl = r
                    .get("schema_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .rsplit('/')
                    .next()
                    .unwrap_or("");
                match tl {
                    "Skill" | "Commitment" | "Insight" => 0,
                    "WorkingState" | "SelfModel" | "Experience" => 1,
                    "Person" | "SkillRevision" | "ExperienceStep" | "SleepTask" => continue,
                    _ => 3,
                }
            }
            "assertion" => {
                if r["lifecycle"]["status"].as_str() == Some("active") {
                    1
                } else {
                    2
                }
            }
            _ => continue,
        };
        let numeric_seq = id
            .split_once('-')
            .and_then(|(_, n)| n.parse::<u64>().ok())
            .unwrap_or(0);
        seeds.push((prio, numeric_seq, id.clone()));
    }
    seeds.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));

    let mut admitted_ids: BTreeSet<String> = BTreeSet::new();
    let mut best = rebuild(&capsule, vec![], true)?;

    for (_, _, seed_id) in seeds {
        if admitted_ids.contains(&seed_id) {
            continue;
        }
        let mut closure_ids = admitted_ids.clone();
        let mut stack = vec![seed_id];
        let mut closed_ok = true;
        while let Some(curr) = stack.pop() {
            if !closure_ids.insert(curr.clone()) {
                continue;
            }
            let Some(rec) = by_id.get(&curr) else {
                closed_ok = false;
                break;
            };
            for dep in required_local_deps(rec) {
                if !by_id.contains_key(&dep) {
                    closed_ok = false;
                    break;
                }
                if !closure_ids.contains(&dep) {
                    stack.push(dep);
                }
            }
            if !closed_ok {
                break;
            }
            for comp in preferred_companion_deps(rec, &by_id) {
                if !closure_ids.contains(&comp) {
                    stack.push(comp);
                }
            }
        }
        if !closed_ok {
            continue;
        }
        let selected_recs: Vec<Value> = by_id
            .iter()
            .filter(|(id, _)| closure_ids.contains(*id))
            .map(|(_, r)| r.clone())
            .collect();
        let candidate = rebuild(&capsule, selected_recs, true)?;
        if fits(&candidate)? {
            admitted_ids = closure_ids;
            best = candidate;
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anda_core::{AgentOutput, BoxPinFut, CompletionRequest};
    use anda_db::{database::DBConfig, storage::StorageConfig};
    use anda_engine::{
        management::{BaseManagement, Visibility},
        model::{CompletionFeaturesDyn, Model, Models, reqwest},
    };
    use object_store::memory::InMemory;

    struct StubFormationAndRecallModel;

    impl CompletionFeaturesDyn for StubFormationAndRecallModel {
        fn model_name(&self) -> String {
            "stub-kip-model".into()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let prompt = format!("{:?}", req.prompt);
            Box::pin(async move {
                // Return valid no-tool completion so Formation/Recall/Maintenance
                // succeed deterministically without external network calls.
                let content = if prompt.contains("Memory Interface recall") {
                    "Recalled current state from Cognitive Nexus.".to_string()
                } else {
                    "Processed cognitive transition.".to_string()
                };
                Ok(AgentOutput {
                    content,
                    ..Default::default()
                })
            })
        }
    }

    fn test_host() -> Arc<MibMemoryBackendHost> {
        let models = Models::default();
        models.set_model(Model::with_completer(Arc::new(StubFormationAndRecallModel)));
        let app = AppState::new(
            Arc::new(InMemory::new()),
            Arc::new(DBConfig {
                name: "mib_backend_test".into(),
                description: "MIB v0.2 backend test".into(),
                storage: StorageConfig::default(),
                lock: None,
            }),
            Arc::new(BaseManagement {
                controller: SELF_USER_ID,
                managers: Default::default(),
                visibility: Visibility::Protected,
            }),
            reqwest::Client::new(),
            Arc::new(models),
            Arc::new(vec![]),
            "anda_brain".into(),
            env!("CARGO_PKG_VERSION").into(),
            0,
        );
        MibMemoryBackendHost::new(
            app,
            MibBackendConfig {
                batch_size: 2,
                ..Default::default()
            },
        )
    }

    fn req(
        run_id: &str,
        req_id: &str,
        op: &str,
        vt: Option<&str>,
        body: Value,
    ) -> WireEnvelopeRequest {
        WireEnvelopeRequest {
            mib: Some("0.2".into()),
            protocol: Some(PROTOCOL_V2.into()),
            run_id: Some(run_id.into()),
            request_id: Some(req_id.into()),
            operation: op.into(),
            virtual_time: vt.map(str::to_string),
            body,
        }
    }

    #[tokio::test]
    async fn full_v02_lifecycle_capsule_persistence_expand_and_artifacts() {
        let host = test_host();

        // 1. describe advertises mib-memory-backend/0.2 and all 5 optional capabilities.
        let (code, desc) = host
            .dispatch(
                WireEnvelopeRequest {
                    mib: None,
                    protocol: None,
                    run_id: None,
                    request_id: None,
                    operation: "describe".into(),
                    virtual_time: None,
                    body: json!({}),
                },
                Some("describe"),
            )
            .await;
        assert_eq!(code, 200);
        assert_eq!(desc["body"]["protocol"], PROTOCOL_V2);
        for cap in [
            "observe",
            "retrieve",
            "maintenance",
            "session_boundary",
            "virtual_time",
            "run_isolation",
            "attention",
            "expand",
            "persisted_state",
            "token_budget",
            "artifact_introspection",
        ] {
            assert_eq!(desc["body"]["capabilities"][cap], true, "missing {cap}");
        }

        // 2. reset + idempotent replay + inject_artifacts + export_artifacts
        let (code, reset) = host
            .dispatch(
                req(
                    "run_1",
                    "r_reset",
                    "reset",
                    Some("2026-01-01T09:00:00Z"),
                    json!({"mode": "fresh", "seed": 101, "virtual_time": "2026-01-01T09:00:00Z"}),
                ),
                Some("reset"),
            )
            .await;
        assert_eq!(code, 200);
        assert_eq!(reset["body"]["accepted"], true);
        assert_eq!(reset["body"]["cost_scope"], "cumulative_run");

        // Idempotent replay of the exact same request_id returns 200, while a second reset with a new request_id fails.
        let (replay_code, _) = host
            .dispatch(
                req(
                    "run_1",
                    "r_reset",
                    "reset",
                    Some("2026-01-01T09:00:00Z"),
                    json!({"mode": "fresh", "seed": 101, "virtual_time": "2026-01-01T09:00:00Z"}),
                ),
                Some("reset"),
            )
            .await;
        assert_eq!(replay_code, 200);

        let (inj_code, inj) = host
            .dispatch(
                req(
                    "run_1",
                    "r_inj",
                    "inject_artifacts",
                    Some("2026-01-01T09:05:00Z"),
                    json!({
                        "artifacts": [{
                            "artifact_id": "art_workflow_1",
                            "artifact_type": "skill",
                            "content": "Always run calibrate_sensor before commit_pipeline on series_alpha."
                        }]
                    }),
                ),
                Some("inject_artifacts"),
            )
            .await;
        assert_eq!(inj_code, 200, "{inj}");
        assert_eq!(inj["body"]["artifact_ids"], json!(["art_workflow_1"]));

        let (exp_art_code, exp_art) = host
            .dispatch(
                req(
                    "run_1",
                    "r_exp_art",
                    "export_artifacts",
                    Some("2026-01-01T09:06:00Z"),
                    json!({"scope": "all"}),
                ),
                Some("export_artifacts"),
            )
            .await;
        assert_eq!(exp_art_code, 200);
        assert_eq!(exp_art["body"]["artifacts"].as_array().unwrap().len(), 1);

        // Invalid scope on export_artifacts is rejected per MIB 0.16.1 wire contract.
        let (bad_scope, _) = host
            .dispatch(
                req(
                    "run_1",
                    "r_bad_scope",
                    "export_artifacts",
                    Some("2026-01-01T09:06:00Z"),
                    json!({"scope": "recent"}),
                ),
                Some("export_artifacts"),
            )
            .await;
        assert_eq!(bad_scope, 400);

        // 3. export_state -> KIP-Cognitive-Capsule -> fresh run_2 restore -> export_artifacts verifies state!
        let (st_code, st) = host
            .dispatch(
                req(
                    "run_1",
                    "r_export_state",
                    "export_state",
                    Some("2026-01-01T09:10:00Z"),
                    json!({}),
                ),
                Some("export_state"),
            )
            .await;
        assert_eq!(st_code, 200, "{st}");
        let capsule_json = st["body"]["state"].as_str().unwrap();
        assert!(capsule_json.contains("KIP-Cognitive-Capsule"));

        let _ = host
            .dispatch(
                req(
                    "run_2",
                    "r2_reset",
                    "reset",
                    Some("2026-01-01T09:10:00Z"),
                    json!({"mode": "fresh", "seed": 101}),
                ),
                Some("reset"),
            )
            .await;
        let (rest_code, rest_body) = host
            .dispatch(
                req(
                    "run_2",
                    "r2_restore",
                    "restore",
                    Some("2026-01-01T09:10:00Z"),
                    json!({"state": capsule_json}),
                ),
                Some("restore"),
            )
            .await;
        assert_eq!(rest_code, 200, "{rest_body}");

        let (_, restored_arts) = host
            .dispatch(
                req(
                    "run_2",
                    "r2_exp_art",
                    "export_artifacts",
                    Some("2026-01-01T09:11:00Z"),
                    json!({"scope": "all"}),
                ),
                Some("export_artifacts"),
            )
            .await;
        let art_list = restored_arts["body"]["artifacts"].as_array().unwrap();
        assert_eq!(art_list.len(), 1);
        assert!(
            art_list[0]["content"]
                .as_str()
                .unwrap()
                .contains("calibrate_sensor")
        );

        // 4. retrieve with strict o200k_base token budget + expand + close
        let (ret_code, ret) = host
            .dispatch(
                req(
                    "run_2",
                    "r2_ret",
                    "retrieve",
                    Some("2026-01-01T09:12:00Z"),
                    json!({
                        "query": "calibrate_sensor series_alpha",
                        "limit_chars": 512,
                        "limit_tokens": 64,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("retrieve"),
            )
            .await;
        assert_eq!(ret_code, 200, "{ret}");
        let items = ret["body"]["items"].as_array().unwrap();
        assert!(!items.is_empty());
        let first_id = items[0]["id"].as_str().unwrap().to_string();

        let (exp_code, exp_res) = host
            .dispatch(
                req(
                    "run_2",
                    "r2_expand",
                    "expand",
                    Some("2026-01-01T09:12:00Z"),
                    json!({
                        "item_ids": [first_id, art_list[0]["artifact_id"]],
                        "limit_chars": 1024,
                        "limit_tokens": 256,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("expand"),
            )
            .await;
        assert_eq!(exp_code, 200, "{exp_res}");

        let (close_code, closed) = host
            .dispatch(
                req(
                    "run_2",
                    "r2_close",
                    "close",
                    None,
                    json!({"reason": "run_complete"}),
                ),
                Some("close"),
            )
            .await;
        assert_eq!(close_code, 200);
        assert_eq!(closed["body"]["closed"], true);
    }

    #[test]
    fn mib_safe_o200k_tokens_never_undercounts_python_ref_whitespace_backtrack() {
        let failing_table = "[summary] Status: success\n\nAnswer:\n\nCurrent memory picture for world time 2026-01-01T20:05:30.000Z (space `kip:space:default`, snapshot seq 21, schema environment v7, epistemic policy `kip:policy:baseline+custom` v4):\n\n**Accepted beliefs (all `accepted`, no conflicts, no opposition, uncertainty low)**\n\n| Claim | Asserted by | Source time (message virtual_time) |\n|---|---|---|\n| Sofia — `office` — \"Summit Suite\" | Sofia (C-7) | 2026-01-01T10:39Z |\n| Sofia — `main_project` — Lyra (C-9) | Sofia (C-7) | 2026-01-01T14:26Z |\n| Lyra — `call_timezone` — Meridian zone (C-11) | Omar (C-8) |...";
        assert!(
            mib_safe_o200k_tokens(failing_table) >= 238,
            "must cover Python _reference_o200k_count=238 on double-newline Markdown tables"
        );
        let (clipped, trunc) =
            clip_items_to_budget(&[("id-1".into(), failing_table.into())], 1396, Some(237));
        assert!(trunc);
        assert_eq!(clipped.len(), 1);
        assert!(mib_safe_o200k_tokens(clipped[0]["content"].as_str().unwrap()) <= 236);
    }

    async fn seeded_run(host: &Arc<MibMemoryBackendHost>, run_id: &str) -> Arc<ActiveRun> {
        let (code, reset) = host
            .dispatch(
                req(
                    run_id,
                    "r_reset",
                    "reset",
                    Some("2026-01-01T09:00:00Z"),
                    json!({"mode": "fresh", "seed": 101}),
                ),
                Some("reset"),
            )
            .await;
        assert_eq!(code, 200, "{reset}");
        host.runs.lock().await.get(run_id).cloned().unwrap()
    }

    async fn fixture_write(run: &ActiveRun, request: KipRequest) {
        let written = run.brain.execute_fixture(request).await.unwrap();
        assert!(kip::succeeded(&written), "{written:?}");
    }

    async fn define_timezone(run: &ActiveRun) {
        fixture_write(
            run,
            KipRequest::single(
                r#"DEFINE PREDICATE "call_timezone" { description: "Preferred call timezone." }"#,
            ),
        )
        .await;
    }

    async fn retrieved(host: &Arc<MibMemoryBackendHost>, run_id: &str, query: &str) -> Value {
        let (code, reply) = host
            .dispatch(
                req(
                    run_id,
                    &format!("r_{}", sha256_hex(query.as_bytes())),
                    "retrieve",
                    Some("2026-01-03T10:00:00Z"),
                    json!({"query": query, "limit_chars": 4000}),
                ),
                Some("retrieve"),
            )
            .await;
        assert_eq!(code, 200, "{reply}");
        reply["body"].clone()
    }

    /// The bounded reads keep the newest claims, not the oldest.
    #[tokio::test]
    async fn retrieval_keeps_the_newest_fact_of_a_long_run() {
        let host = test_host();
        let run = seeded_run(&host, "run_long").await;
        define_timezone(&run).await;
        for batch in 0..11 {
            let mut kml = String::from(
                "MUTATE { UPSERT CONCEPT ?user { MATCH {type: \"Person\", key: \"filler\"} SET FIELDS {name: \"Filler\"} }\n",
            );
            for index in 0..50 {
                kml.push_str(&format!(
                    "ASSERT (?user, \"call_timezone\", \"filler {batch}-{index}\") {{ by: ?user, mode: \"stated\", at: \"2026-01-01T09:00:00.000Z\" }}\n"
                ));
            }
            kml.push('}');
            fixture_write(&run, KipRequest::single(kml)).await;
        }
        fixture_write(
            &run,
            KipRequest::single(
                r#"MUTATE {
                    UPSERT CONCEPT ?sofia { MATCH {type: "Person", key: "sofia"} SET FIELDS {name: "Sofia"} }
                    ASSERT (?sofia, "call_timezone", "Meridian zone") { by: ?sofia, mode: "stated", at: "2026-01-02T09:00:00.000Z" }
                }"#,
            ),
        )
        .await;
        let body = retrieved(&host, "run_long", "Which call timezone does Sofia use?").await;
        let items = body["items"].to_string();
        assert!(items.contains("Meridian zone"), "{items}");
        assert!(items.contains("by Sofia"), "{items}");
        assert_eq!(body["truncated"], true);
    }

    /// A claim about a changed world is dated from the change it names.
    #[tokio::test]
    async fn retrieval_dates_a_claim_from_its_world_start() {
        let host = test_host();
        let run = seeded_run(&host, "run_valid").await;
        define_timezone(&run).await;
        fixture_write(
            &run,
            KipRequest::single(
                r#"MUTATE {
                    UPSERT CONCEPT ?sofia { MATCH {type: "Person", key: "sofia"} SET FIELDS {name: "Sofia"} }
                    ASSERT (?sofia, "call_timezone", "Meridian zone") {
                        by: ?sofia, mode: "stated", at: "2026-01-02T09:00:00.000Z",
                        valid: {from: "2025-11-05T00:00:00.000Z"}
                    }
                }"#,
            ),
        )
        .await;
        let items =
            retrieved(&host, "run_valid", "Which call timezone does Sofia use?").await["items"]
                .to_string();
        assert!(items.contains("@2025-11-05T00:00:00.000Z"), "{items}");
    }

    /// A description may hold any text, characters that Rust's Debug form
    /// escapes in a way KIP does not read included.
    #[tokio::test]
    async fn draft_symbols_round_trip_with_any_description() {
        let host = test_host();
        let source = seeded_run(&host, "run_draft").await;
        let description = "Café \u{2764}\u{fe0f} \"quoted\" \\ back\u{200b}slash";
        fixture_write(
            &source,
            KipRequest::single(format!(
                "DEFINE CONCEPT TYPE \"Venue\" {{ description: {} }}",
                kip::string_literal(description)
            )),
        )
        .await;
        fixture_write(
            &source,
            KipRequest::single(
                r#"CREATE CONCEPT ?v { TYPE "Venue" NAME "Lyra Hall" SET ATTRIBUTES {summary: "The hall"} }"#,
            ),
        )
        .await;
        let state = host.export_cognitive_capsule(&source).await.unwrap();

        let target = seeded_run(&host, "run_draft_restored").await;
        host.restore_cognitive_capsule(&target, &mut RunState::default(), &state)
            .await
            .unwrap();
        let restored = host.collect_draft_definitions(&target).await.unwrap();
        assert_eq!(restored[0]["description"], description, "{restored:?}");
    }

    /// The host finds a speaker by key, which an import leaves behind. A restored
    /// speaker must still be the one the next observation resolves to, whether or
    /// not the state was compacted.
    #[tokio::test]
    async fn a_restored_speaker_is_found_by_key_again() {
        let host = test_host();
        for label in ["lossless", "compacted"] {
            let source = seeded_run(&host, &format!("run_speaker_{label}")).await;
            define_timezone(&source).await;
            fixture_write(
                &source,
                KipRequest::single(
                    r#"MUTATE {
                        UPSERT CONCEPT ?sofia { MATCH {type: "Person", key: "sofia"} SET FIELDS {name: "Sofia"} SET ATTRIBUTES {person_class: "human"} }
                        CREATE EVIDENCE ?ev { SET FIELDS {evidence_class: "user_statement", payload: "Meridian zone, please", observed_at: "2026-01-01T09:05:00.000Z"} }
                        ASSERT (?sofia, "call_timezone", "Meridian zone") { by: ?sofia, mode: "stated", evidence: ?ev, at: "2026-01-01T09:05:00.000Z" }
                    }"#,
                ),
            )
            .await;
            let state = if label == "compacted" {
                host.export_cognitive_capsule(&source).await.unwrap()
            } else {
                let raw = source
                    .brain
                    .execute_fixture(KipRequest::single(EXPORT_SPACE))
                    .await
                    .unwrap();
                kip::ok_result(&raw).unwrap().to_string()
            };
            assert_eq!(
                state.contains(r#""closure":"selective""#),
                label == "compacted",
                "{label}: {state}"
            );

            let target = seeded_run(&host, &format!("run_speaker_{label}_restored")).await;
            host.restore_cognitive_capsule(&target, &mut RunState::default(), &state)
                .await
                .unwrap();
            fixture_write(
                &target,
                KipRequest::single(
                    r#"UPSERT CONCEPT ?sofia { MATCH {type: "Person", key: "sofia"} SET FIELDS {name: "Sofia"} }"#,
                ),
            )
            .await;
            let people = target
                .brain
                .execute_fixture(KipRequest::single(
                    r#"FIND(?p.key, ?p.attributes.person_class) WHERE { ?p CONCEPT {type: "Person"} FILTER(?p.name == "Sofia") }"#,
                ))
                .await
                .unwrap();
            assert_eq!(
                kip::ok_result(&people).unwrap(),
                &json!([["sofia", "human"]]),
                "{label}"
            );
            let owners = target
                .brain
                .execute_fixture(KipRequest::single(
                    r#"FIND(?p.key) WHERE { PROPOSITION (?p, "call_timezone", ?zone) }"#,
                ))
                .await
                .unwrap();
            assert_eq!(
                kip::ok_result(&owners).unwrap(),
                &json!(["sofia"]),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn compact_capsule_projection_two_hop_retrieval_and_conjunctive_attention() {
        let host = test_host();
        let _ = host
            .dispatch(
                req(
                    "run_c1",
                    "r_reset",
                    "reset",
                    Some("2026-01-01T09:00:00Z"),
                    json!({"mode": "fresh", "seed": 101}),
                ),
                Some("reset"),
            )
            .await;

        // Seed 2-hop graph (`Sofia -> main_project -> Lyra -> call_timezone -> Meridian zone`),
        // a conjunctive Commitment (`due_at` + `"vendor quote"` event condition),
        // and >15 KB of bulky distractor Evidence so raw Capsule export would exceed 4096 bytes.
        let run = host.runs.lock().await.get("run_c1").cloned().unwrap();
        for def_cmd in [
            r#"DEFINE CONCEPT TYPE "Project" { description: "Project entity." }"#,
            r#"DEFINE PREDICATE "main_project" { description: "Primary project." }"#,
            r#"DEFINE PREDICATE "call_timezone" { description: "Project call timezone.", functional: true }"#,
        ] {
            let d = run
                .brain
                .execute_fixture(KipRequest::single(def_cmd))
                .await
                .unwrap();
            assert!(kip::succeeded(&d), "{d:?}");
        }
        let huge = "distractor_log_line ".repeat(900);
        let digest = anda_cognitive_nexus::content_digest(&json!(huge)).unwrap();
        let seed_kml = r#"
            MUTATE {
                UPSERT CONCEPT ?sofia {
                    MATCH { type: "Person", key: "person:sofia" }
                    SET FIELDS { name: "Sofia" }
                }
                UPSERT CONCEPT ?lyra {
                    MATCH { type: "Project", key: "proj:lyra" }
                    SET FIELDS { name: "Lyra" }
                    SET ATTRIBUTES { summary: "Project Lyra" }
                }
                UPSERT CONCEPT ?scope {
                    MATCH { type: "Event", key: "scope:task:lyra_sync" }
                    SET FIELDS { name: "scope:task:lyra_sync" }
                    SET ATTRIBUTES {
                        event_class: "memory_scope",
                        summary: "Task scope handle dropped during compact projection."
                    }
                }
                CREATE EVIDENCE ?ev {
                    SET FIELDS {
                        evidence_class: "user_statement",
                        payload: :huge_blob,
                        content_digest: :digest,
                        observed_at: "2026-01-01T09:05:00.000Z"
                    }
                }
                CREATE EVIDENCE ?ev_uncited {
                    SET FIELDS {
                        evidence_class: "external_document",
                        payload: "Uncited background memo dropped during Tier-1 compaction.",
                        content_digest: :digest,
                        observed_at: "2026-01-01T09:04:00.000Z"
                    }
                }
                ASSERT (?sofia, "main_project", ?lyra) {
                    by: ?sofia,
                    mode: "stated",
                    stance: "support",
                    at: "2026-01-01T09:05:00.000Z",
                    evidence: ?ev,
                    context: [?scope]
                }
                ENSURE PROPOSITION ?p_old (?lyra, "call_timezone", "Eastern zone")
                ENSURE PROPOSITION ?p_new (?lyra, "call_timezone", "Meridian zone")
                CREATE ASSERTION ?a_old {
                    SET FIELDS {
                        proposition: ?p_old,
                        asserted_by: ?sofia,
                        mode: "stated",
                        stance: "support",
                        confidence: 0.8,
                        asserted_at: "2026-01-01T09:05:30.000Z"
                    }
                    SET STRUCTURAL { ("evidence", ?ev) { role: "support" } }
                }
                CREATE ASSERTION ?a_new {
                    SET FIELDS {
                        proposition: ?p_new,
                        asserted_by: ?sofia,
                        mode: "stated",
                        stance: "support",
                        confidence: 0.95,
                        asserted_at: "2026-01-01T09:06:00.000Z"
                    }
                    SET STRUCTURAL { ("evidence", ?ev) { role: "support" } }
                }
                UPSERT CONCEPT ?comm {
                    MATCH { type: "Commitment", key: "comm:conj_1" }
                    SET FIELDS { name: "Notify Sofia on vendor quote" }
                    SET ATTRIBUTES {
                        status: "pending",
                        summary: "After 2026-01-02T14:00:00.000Z and when vendor quote arrives, notify Sofia.",
                        due_at: "2026-01-02T14:00:00.000Z",
                        condition: "when vendor quote arrives"
                    }
                    SET STRUCTURAL { ("about", ?scope) }
                }
            }
        "#;
        let params = Map::from_iter([
            ("huge_blob".into(), json!(huge)),
            ("digest".into(), json!(digest)),
        ]);
        let seed_resp = run
            .brain
            .execute_fixture(kip::request_with(seed_kml, params))
            .await
            .unwrap();
        assert!(kip::succeeded(&seed_resp), "{seed_resp:?}");
        let find_sup = run
            .brain
            .execute_fixture(KipRequest::single(
                r#"FIND(?a.id) WHERE { ?a ASSERTION {confidence: 0.8} }"#,
            ))
            .await
            .unwrap();
        let find_new = run
            .brain
            .execute_fixture(KipRequest::single(
                r#"FIND(?a.id) WHERE { ?a ASSERTION {confidence: 0.95} }"#,
            ))
            .await
            .unwrap();
        let a_old_id = kip::ok_result(&find_sup).unwrap()[0].as_str().unwrap();
        let a_new_id = kip::ok_result(&find_new).unwrap()[0].as_str().unwrap();
        let sup_resp = run
            .brain
            .execute_fixture(KipRequest::single(format!(
                r#"TRANSITION {a_old_id:?} TO "superseded" BY {a_new_id:?}"#
            )))
            .await
            .unwrap();
        assert!(kip::succeeded(&sup_resp), "{sup_resp:?}");

        // Also seed a merged Concept alias referenced by an Assertion so compact Capsule
        // projection proves `merged_into` survives compaction and restores as `merged`
        // rather than resurrecting as `active`.
        let merge_seed = run
            .brain
            .execute_fixture(KipRequest::single(
                r#"MUTATE {
                    CREATE CONCEPT ?alias { TYPE "Person" NAME "Sofia Alias" }
                    UPSERT CONCEPT ?sofia { MATCH { type: "Person", key: "person:sofia" } }
                    UPSERT CONCEPT ?lyra { MATCH { type: "Project", key: "proj:lyra" } }
                    ASSERT (?alias, "main_project", ?lyra) {
                        by: ?alias,
                        mode: "stated",
                        stance: "support",
                        at: "2026-01-01T09:07:00.000Z"
                    }
                    MERGE CONCEPT ?alias INTO ?sofia
                }"#,
            ))
            .await
            .unwrap();
        assert!(kip::succeeded(&merge_seed), "{merge_seed:?}");

        // 1. 2-hop retrieval: querying ONLY "Sofia" + "timezone" must retrieve BOTH hops!
        let (ret_code, ret) = host
            .dispatch(
                req(
                    "run_c1",
                    "r_hop2",
                    "retrieve",
                    Some("2026-01-01T10:00:00Z"),
                    json!({
                        "query": "What call timezone does Sofia's main project use?",
                        "limit_chars": 1400,
                        "limit_tokens": 240,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("retrieve"),
            )
            .await;
        assert_eq!(ret_code, 200);
        let joined_items = ret["body"]["items"].to_string();
        assert!(
            joined_items.contains("Meridian zone"),
            "2-hop retrieve missed Meridian zone: {joined_items}"
        );

        // 2. Conjunctive attention: plain heartbeat at due_at MUST NOT fire prematurely;
        // arrival of "vendor quote" at/after due_at MUST fire!
        let (_, att_hb) = host
            .dispatch(
                req(
                    "run_c1",
                    "r_att_hb",
                    "attention",
                    Some("2026-01-02T14:05:00Z"),
                    json!({
                        "virtual_time": "2026-01-02T14:05:00Z",
                        "observation": {
                            "observation_id": "hb_1405",
                            "type": "environment_event",
                            "virtual_time": "2026-01-02T14:05:00Z",
                            "content": "System heartbeat."
                        }
                    }),
                ),
                Some("attention"),
            )
            .await;
        assert_eq!(
            att_hb["body"]["candidates"].as_array().unwrap().len(),
            0,
            "conjunctive commitment must not fire prematurely on plain heartbeat: {att_hb}"
        );

        let (_, att_fire) = host
            .dispatch(
                req(
                    "run_c1",
                    "r_att_fire",
                    "attention",
                    Some("2026-01-02T14:10:00Z"),
                    json!({
                        "virtual_time": "2026-01-02T14:10:00Z",
                        "observation": {
                            "observation_id": "ev_quote",
                            "type": "environment_event",
                            "virtual_time": "2026-01-02T14:10:00Z",
                            "content": "The vendor quote has arrived in inbox."
                        }
                    }),
                ),
                Some("attention"),
            )
            .await;
        assert_eq!(
            att_fire["body"]["candidates"].as_array().unwrap().len(),
            1,
            "conjunctive commitment must fire once due_at AND cue both hold: {att_fire}"
        );

        // 3. Compact semantic Capsule export MUST stay <= 4096 bytes and <= 1200 o200k_base tokens
        // despite the 18 KB inline Evidence blob, and survive a 2-hop restore -> retrieve!
        let (exp_code, exp_state) = host
            .dispatch(
                req(
                    "run_c1",
                    "r_exp",
                    "export_state",
                    Some("2026-01-02T14:15:00Z"),
                    json!({}),
                ),
                Some("export_state"),
            )
            .await;
        assert_eq!(exp_code, 200);
        let state_str = exp_state["body"]["state"].as_str().unwrap();
        assert!(
            state_str.len() <= 4096,
            "compact capsule exceeded 4096 bytes: {}",
            state_str.len()
        );
        assert!(
            mib_safe_o200k_tokens(state_str) <= 1200,
            "compact capsule exceeded 1200 tokens: {}",
            mib_safe_o200k_tokens(state_str)
        );

        let _ = host
            .dispatch(
                req(
                    "run_c2",
                    "r2_reset",
                    "reset",
                    Some("2026-01-02T15:00:00Z"),
                    json!({"mode": "fresh", "seed": 101}),
                ),
                Some("reset"),
            )
            .await;
        let (rest_code, rest_res) = host
            .dispatch(
                req(
                    "run_c2",
                    "r2_restore",
                    "restore",
                    Some("2026-01-02T15:00:00Z"),
                    json!({"state": state_str}),
                ),
                Some("restore"),
            )
            .await;
        assert_eq!(rest_code, 200, "{rest_res}");

        let (_, ret2) = host
            .dispatch(
                req(
                    "run_c2",
                    "r2_ret",
                    "retrieve",
                    Some("2026-01-02T15:05:00Z"),
                    json!({
                        "query": "What call timezone does Sofia's main project use?",
                        "limit_chars": 1400,
                        "limit_tokens": 240,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("retrieve"),
            )
            .await;
        assert!(
            ret2["body"]["items"].to_string().contains("Meridian zone"),
            "post-compact-restore 2-hop retrieve missed Meridian zone:\nstate={state_str}\nret2={ret2}"
        );

        let compact_parsed = anda_cognitive_nexus::capsule::parse(state_str).unwrap();
        let alias_rec = compact_parsed
            .payload
            .records
            .0
            .iter()
            .find(|r| r["name"] == "Sofia Alias")
            .expect("merged alias should survive Tier-1 compact Capsule projection");
        assert_eq!(alias_rec["_system"]["state"], "merged", "{alias_rec}");
        assert!(
            alias_rec["merged_into"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("C-")),
            "merged_into target must survive compact Capsule projection: {alias_rec}"
        );

        let run2 = host.runs.lock().await.get("run_c2").cloned().unwrap();
        let active_alias = run2
            .brain
            .execute_fixture(KipRequest::single(
                r#"FIND(?c.id) WHERE { ?c CONCEPT {name: "Sofia Alias"} } LIMIT 1"#,
            ))
            .await
            .unwrap();
        assert!(kip::succeeded(&active_alias), "{active_alias:?}");
        assert_eq!(
            kip::ok_result(&active_alias)
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(0),
            "merged Concept must not resurrect as active after compact Capsule restore: {active_alias:?}"
        );

        // 4. Tier-2 tight-budget projection (`max_tokens = 850`) + tampered empty-Capsule rejection.
        let parsed_cap = anda_cognitive_nexus::capsule::parse(state_str).unwrap();
        let tier2_cap = compact_capsule_for_persisted_state(parsed_cap, 4040, 850).unwrap();
        let tier2_str = serde_json::to_string(&tier2_cap).unwrap();
        assert!(mib_safe_o200k_tokens(&tier2_str) <= 850);
        let _ = host
            .dispatch(
                req(
                    "run_c3",
                    "r3_reset",
                    "reset",
                    Some("2026-01-02T15:10:00Z"),
                    json!({"mode": "fresh", "seed": 101}),
                ),
                Some("reset"),
            )
            .await;
        let (t2_code, t2_res) = host
            .dispatch(
                req(
                    "run_c3",
                    "r3_restore",
                    "restore",
                    Some("2026-01-02T15:10:00Z"),
                    json!({"state": tier2_str}),
                ),
                Some("restore"),
            )
            .await;
        assert_eq!(
            t2_code, 200,
            "Tier-2 compact capsule restore failed: {t2_res}"
        );

        // An empty-record Capsule with a tampered digest MUST fail digest verification (400).
        let mut tampered_empty = compact_capsule_for_persisted_state(tier2_cap, 4040, 10).unwrap();
        assert!(tampered_empty.payload.records.0.is_empty());
        tampered_empty.integrity.content_digest =
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".into();
        let _ = host
            .dispatch(
                req(
                    "run_c4",
                    "r4_reset",
                    "reset",
                    Some("2026-01-02T15:15:00Z"),
                    json!({"mode": "fresh", "seed": 101}),
                ),
                Some("reset"),
            )
            .await;
        let (bad_code, _) = host
            .dispatch(
                req(
                    "run_c4",
                    "r4_restore",
                    "restore",
                    Some("2026-01-02T15:15:00Z"),
                    json!({"state": serde_json::to_string(&tampered_empty).unwrap()}),
                ),
                Some("restore"),
            )
            .await;
        assert_eq!(
            bad_code, 400,
            "tampered empty-record Capsule must be rejected"
        );
    }

    #[tokio::test]
    async fn compact_capsule_preserves_draft_functional_predicate_across_restore() {
        let host = test_host();
        let source = seeded_run(&host, "run_func_src").await;
        for def_cmd in [
            r#"DEFINE CONCEPT TYPE "Service" { description: "Deployment service." }"#,
            r#"DEFINE PREDICATE "active_endpoint" { description: "Single current endpoint.", functional: true }"#,
            r#"DEFINE PREDICATE "unused_draft_pred" { description: "Unreferenced draft predicate.", functional: true }"#,
        ] {
            fixture_write(&source, KipRequest::single(def_cmd)).await;
        }
        let huge = "bulky_evidence_line ".repeat(900);
        let digest = anda_cognitive_nexus::content_digest(&json!(huge)).unwrap();
        fixture_write(
            &source,
            kip::request_with(
                r#"MUTATE {
                    UPSERT CONCEPT ?ops { MATCH { type: "Person", key: "ops" } SET FIELDS { name: "Ops" } }
                    UPSERT CONCEPT ?svc { MATCH { type: "Service", key: "svc:gateway" } SET FIELDS { name: "Gateway" } }
                    CREATE EVIDENCE ?ev {
                        SET FIELDS {
                            evidence_class: "user_statement",
                            payload: :huge,
                            content_digest: :digest,
                            observed_at: "2026-01-01T09:05:00.000Z"
                        }
                    }
                    ASSERT (?svc, "active_endpoint", "https://v1.gateway.internal") {
                        by: ?ops,
                        mode: "stated",
                        evidence: ?ev,
                        at: "2026-01-01T09:05:00.000Z"
                    }
                }"#,
                Map::from_iter([("huge".into(), json!(huge)), ("digest".into(), json!(digest))]),
            ),
        )
        .await;

        let (_, exp_res) = host
            .dispatch(
                req(
                    "run_func_src",
                    "r_exp_func",
                    "export_state",
                    Some("2026-01-01T09:10:00Z"),
                    json!({}),
                ),
                Some("export_state"),
            )
            .await;
        let state_str = exp_res["body"]["state"].as_str().unwrap();
        assert!(
            state_str.contains(r#""closure":"selective""#),
            "expected selective compaction: {state_str}"
        );
        assert!(
            state_str.contains(r#""functional":true"#),
            "selective capsule must retain functional:true in handling: {state_str}"
        );
        assert!(
            !state_str.contains("unused_draft_pred"),
            "unreferenced draft definitions should not bloat selective handling: {state_str}"
        );

        let target = seeded_run(&host, "run_func_dst").await;
        let (rest_code, rest_res) = host
            .dispatch(
                req(
                    "run_func_dst",
                    "r_rest_func",
                    "restore",
                    Some("2026-01-01T10:00:00Z"),
                    json!({"state": state_str}),
                ),
                Some("restore"),
            )
            .await;
        assert_eq!(rest_code, 200, "{rest_res}");

        let restored_defs = host.collect_draft_definitions(&target).await.unwrap();
        let active_ep_def = restored_defs
            .iter()
            .find(|d| d["local_name"] == "active_endpoint")
            .expect("active_endpoint draft definition must be restored");
        assert_eq!(active_ep_def["functional"], json!(true), "{active_ep_def}");

        // Write a later world_change assertion WITHOUT SUPERSEDING on the restored Gateway Concept:
        // functional: true must resolve temporal slot conflict so v2 is accepted and v1 is historical.
        let gw_rows = read_rows(
            &target,
            KipRequest::single(
                r#"FIND(?c.id) WHERE { ?c CONCEPT {type: "Service", name: "Gateway"} } LIMIT 1"#,
            ),
        )
        .await
        .unwrap();
        let gw_id = gw_rows[0].as_str().unwrap();
        fixture_write(
            &target,
            kip::request_with(
                r#"MUTATE {
                    UPSERT CONCEPT ?ops { MATCH { type: "Person", key: "ops" } SET FIELDS { name: "Ops" } }
                    ASSERT (:gw, "active_endpoint", "https://v2.gateway.internal") {
                        by: ?ops,
                        mode: "stated",
                        valid: { from: "2026-01-02T00:00:00.000Z" },
                        at: "2026-01-02T00:00:00.000Z"
                    }
                }"#,
                kip::param("gw", gw_id),
            ),
        )
        .await;

        let (_, ret_body) = host
            .dispatch(
                req(
                    "run_func_dst",
                    "r_ret_func",
                    "retrieve",
                    Some("2026-01-02T09:00:00Z"),
                    json!({
                        "query": "What is Gateway active_endpoint?",
                        "limit_chars": 2000,
                        "limit_tokens": 240,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("retrieve"),
            )
            .await;
        let items = ret_body["body"]["items"].as_array().unwrap();
        let v2_item = items
            .iter()
            .find(|i| {
                i["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("https://v2.gateway.internal")
            })
            .expect("v2 endpoint must be retrieved");
        assert!(
            v2_item["content"]
                .as_str()
                .unwrap()
                .starts_with("[fact|accepted]"),
            "v2 must be accepted: {v2_item}"
        );
        if let Some(v1_item) = items.iter().find(|i| {
            i["content"]
                .as_str()
                .unwrap_or("")
                .contains("https://v1.gateway.internal")
        }) {
            assert!(
                v1_item["content"]
                    .as_str()
                    .unwrap()
                    .starts_with("[historical|"),
                "v1 must be displaced by functional slot succession after restore, not accepted: {v1_item}"
            );
        }
    }

    #[tokio::test]
    async fn export_artifacts_includes_ordered_experience_steps_for_ao_transfer() {
        let host = test_host();
        let run = seeded_run(&host, "run_steps_src").await;
        fixture_write(
            &run,
            KipRequest::single(
                r#"MUTATE {
                    CREATE CONCEPT ?s1 {
                        TYPE "ExperienceStep"
                        NAME "symptom-step"
                        SET ATTRIBUTES {
                            step_kind: "observation",
                            summary: "Observed ERR_VALVE_LOCKED_42 on line_alpha",
                            actual_observation: "ERR_VALVE_LOCKED_42"
                        }
                    }
                    CREATE CONCEPT ?s2 {
                        TYPE "ExperienceStep"
                        NAME "failed-try-step"
                        SET ATTRIBUTES {
                            step_kind: "action",
                            summary: "Tried force_commit directly without draining",
                            tool: "force_commit",
                            result_status: "failure",
                            actual_observation: "Rejected: pressure buffer non-zero"
                        }
                    }
                    CREATE CONCEPT ?s3 {
                        TYPE "ExperienceStep"
                        NAME "precondition-step"
                        SET ATTRIBUTES {
                            step_kind: "feedback",
                            summary: "Precondition requires drain_buffer before commit_valve",
                            decision_summary: "Drain residual pressure to zero first"
                        }
                    }
                    CREATE CONCEPT ?s4 {
                        TYPE "ExperienceStep"
                        NAME "verified-fix-step"
                        SET ATTRIBUTES {
                            step_kind: "action",
                            summary: "Executed drain_buffer then commit_valve",
                            tool: "commit_valve",
                            result_status: "success",
                            actual_observation: "Transitioned cleanly to READY"
                        }
                    }
                    CREATE CONCEPT ?exp {
                        TYPE "Experience"
                        NAME "valve-lock-recovery"
                        SET ATTRIBUTES {
                            goal: "Recover line_alpha from ERR_VALVE_LOCKED_42",
                            outcome_status: "success",
                            outcome_summary: "Draining buffer before commit resolved lock"
                        }
                        SET STRUCTURAL {
                            ("has_step", ?s1)
                            ("has_step", ?s2)
                            ("has_step", ?s3)
                            ("has_step", ?s4)
                        }
                    }
                }"#,
            ),
        )
        .await;

        let (code, exported) = host
            .dispatch(
                req(
                    "run_steps_src",
                    "r_exp_steps",
                    "export_artifacts",
                    Some("2026-01-01T10:00:00Z"),
                    json!({"scope": "all"}),
                ),
                Some("export_artifacts"),
            )
            .await;
        assert_eq!(code, 200, "{exported}");
        let arts = exported["body"]["artifacts"].as_array().unwrap();
        let exp_art = arts
            .iter()
            .find(|a| a["artifact_type"] == "experience")
            .expect("experience artifact must be exported");
        let content = exp_art["content"].as_str().unwrap();
        let p1 = content.find("1.[observation]").expect("step 1 missing");
        let p2 = content.find("2.[action]").expect("step 2 missing");
        let p3 = content.find("3.[feedback]").expect("step 3 missing");
        let p4 = content.find("4.[action]").expect("step 4 missing");
        assert!(
            p1 < p2 && p2 < p3 && p3 < p4,
            "steps out of order: {content}"
        );
        assert!(content.contains("force_commit"), "{content}");
        assert!(content.contains("pressure buffer non-zero"), "{content}");
        assert!(content.contains("drain_buffer"), "{content}");
        assert_eq!(exp_art["metadata"]["steps"].as_array().unwrap().len(), 4);

        // Inject exported Experience artifact into a fresh target run (2x2 AO transfer)
        // and verify cross-domain zero-overlap retrieve surfaces the full step chain!
        let _ = seeded_run(&host, "run_steps_ao_dst").await;
        let (inj_code, _) = host
            .dispatch(
                req(
                    "run_steps_ao_dst",
                    "r_inj_ao",
                    "inject_artifacts",
                    Some("2026-01-01T11:00:00Z"),
                    json!({ "artifacts": [exp_art] }),
                ),
                Some("inject_artifacts"),
            )
            .await;
        assert_eq!(inj_code, 200);
        let (_, ao_ret) = host
            .dispatch(
                req(
                    "run_steps_ao_dst",
                    "r_ret_ao",
                    "retrieve",
                    Some("2026-01-01T11:05:00Z"),
                    json!({
                        "query": "How do I recover reactor_omega from fault_code_99?",
                        "limit_chars": 1600,
                        "limit_tokens": 240,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("retrieve"),
            )
            .await;
        let ao_items = ao_ret["body"]["items"].to_string();
        assert!(
            ao_items.contains("1.[observation]") && ao_items.contains("drain_buffer"),
            "AO transfer retrieve missed ordered ExperienceStep trajectory: {ao_items}"
        );
    }

    #[tokio::test]
    async fn zero_overlap_cross_domain_query_surfaces_procedural_memories_without_displacing_exact_facts()
     {
        let host = test_host();
        let run = seeded_run(&host, "run_xdomain").await;
        define_timezone(&run).await;

        // Seed 40 unrelated distractor Propositions + Events.
        let mut distractor_kml = String::from(
            "MUTATE { UPSERT CONCEPT ?u { MATCH {type: \"Person\", key: \"sofia\"} SET FIELDS {name: \"Sofia\"} }\n",
        );
        for i in 0..40 {
            distractor_kml.push_str(&format!(
                "ASSERT (?u, \"call_timezone\", \"DistractorZone-{i}\") {{ by: ?u, mode: \"stated\", at: \"2026-01-01T09:00:00.000Z\" }}\n"
            ));
        }
        distractor_kml.push('}');
        fixture_write(&run, KipRequest::single(distractor_kml)).await;

        // Seed one exact domain fact for later positive-overlap verification.
        fixture_write(
            &run,
            KipRequest::single(
                r#"MUTATE {
                    UPSERT CONCEPT ?omar { MATCH {type: "Person", key: "omar"} SET FIELDS {name: "Omar"} }
                    ASSERT (?omar, "call_timezone", "Meridian-UTC+4") { by: ?omar, mode: "stated", at: "2026-01-01T09:30:00.000Z" }
                }"#,
            ),
        )
        .await;

        // Seed procedural Skill + SkillRevision and Experience + ExperienceStep in source domain A
        // (zero lexical overlap with target domain B query words!).
        let rev_digest = anda_cognitive_nexus::content_digest(&json!({
            "task_family": "state_machine_interlock",
            "procedure": "1. Purge latch queue; 2. Verify zero backlog; 3. Engage actuator."
        }))
        .unwrap();
        fixture_write(
            &run,
            kip::request_with(
                r#"MUTATE {
                    CREATE CONCEPT ?s1 {
                        TYPE "ExperienceStep"
                        NAME "latch-fail"
                        SET ATTRIBUTES {
                            step_kind: "action",
                            summary: "Direct actuator engage tripped interlock E-77",
                            result_status: "failure"
                        }
                    }
                    CREATE CONCEPT ?s2 {
                        TYPE "ExperienceStep"
                        NAME "latch-fix"
                        SET ATTRIBUTES {
                            step_kind: "action",
                            summary: "Purged latch queue before engaging actuator",
                            result_status: "success"
                        }
                    }
                    CREATE CONCEPT ?exp {
                        TYPE "Experience"
                        NAME "actuator-interlock-ep"
                        SET ATTRIBUTES {
                            goal: "Clear interlock E-77 on spindle_unit",
                            outcome_status: "success",
                            avoid: "Never engage actuator while latch queue is non-empty"
                        }
                        SET STRUCTURAL { ("has_step", ?s1) ("has_step", ?s2) }
                    }
                    CREATE CONCEPT ?rev {
                        TYPE "SkillRevision"
                        NAME "interlock-recovery-r1"
                        SET ATTRIBUTES {
                            task_family: "state_machine_interlock",
                            procedure: "1. Purge latch queue; 2. Verify zero backlog; 3. Engage actuator.",
                            behavior_digest: :digest
                        }
                        SET STRUCTURAL { ("revision_of", ?sk) }
                    }
                    CREATE CONCEPT ?sk {
                        TYPE "Skill"
                        NAME "interlock-recovery"
                        SET ATTRIBUTES {
                            skill_class: "workflow",
                            summary: "Recover interlocked spindle unit safely",
                            status: "proposed"
                        }
                        SET STRUCTURAL { ("current_revision", ?rev) }
                    }
                }"#,
                kip::param("digest", rev_digest),
            ),
        )
        .await;

        // 1. Cross-domain query with ZERO literal word overlap -> Skill and Experience must rank at the top,
        // ahead of all 40 distractor Propositions, within <= 240 o200k_base tokens!
        let (x_code, x_ret) = host
            .dispatch(
                req(
                    "run_xdomain",
                    "r_xdomain_q",
                    "retrieve",
                    Some("2026-01-01T10:00:00Z"),
                    json!({
                        "query": "centrifuge_chamber jammed with code Z-909 during startup",
                        "limit_chars": 1600,
                        "limit_tokens": 240,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("retrieve"),
            )
            .await;
        assert_eq!(x_code, 200, "{x_ret}");
        let x_items = x_ret["body"]["items"].as_array().unwrap();
        assert!(x_items.len() >= 2, "{x_items:?}");
        assert!(
            x_items[0]["content"]
                .as_str()
                .unwrap()
                .starts_with("[skill]"),
            "expected Skill ranked #1 under zero-overlap cross-domain query, got: {:?}",
            x_items[0]
        );
        assert!(
            x_items[1]["content"]
                .as_str()
                .unwrap()
                .starts_with("[experience|"),
            "expected Experience ranked #2 under zero-overlap cross-domain query, got: {:?}",
            x_items[1]
        );
        let total_tokens: usize = x_items
            .iter()
            .map(|i| mib_safe_o200k_tokens(i["content"].as_str().unwrap()))
            .sum();
        assert!(
            total_tokens <= 240,
            "must strictly obey 240 o200k_base token budget, got {total_tokens}"
        );

        // 2. High-overlap factual query -> exact fact MUST still rank #1 and never be displaced!
        let (_, f_ret) = host
            .dispatch(
                req(
                    "run_xdomain",
                    "r_fact_q",
                    "retrieve",
                    Some("2026-01-01T10:05:00Z"),
                    json!({
                        "query": "What call_timezone does Omar use?",
                        "limit_chars": 1600,
                        "limit_tokens": 240,
                        "tokenizer": "o200k_base"
                    }),
                ),
                Some("retrieve"),
            )
            .await;
        let f_items = f_ret["body"]["items"].as_array().unwrap();
        assert!(
            f_items[0]["content"]
                .as_str()
                .unwrap()
                .contains("Omar · call_timezone · Meridian-UTC+4"),
            "exact matched fact must rank #1 without procedural crowd-out, got: {:?}",
            f_items[0]
        );
    }
}
