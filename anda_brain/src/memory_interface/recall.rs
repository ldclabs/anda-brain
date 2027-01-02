//! recall (MI §4–§6): a bounded briefing, an evidence expansion, or the
//! attention raised since a cursor.
//!
//! The host owns everything but relevance. It waits on the `after` barrier,
//! runs one Recall pass for the question (the model finds what bears on it),
//! and then builds the briefing itself: each cited claim's final belief is
//! re-read through `BELIEF` under the request's scope and world time,
//! out-of-scope memory is dropped, and the seven channels come from host
//! reads — constraints and commitments exactly, experiences, failures and
//! skills by a bounded search, dependencies from the returned items' own
//! validity. Required constraints and warnings are never dropped for the
//! output budget; what does not fit makes coverage incomplete. The basis,
//! coverage, plans and pinned element versions are retained behind
//! `basis_ref`, so `detail: "evidence"` reads what produced the result and
//! never a newer version. Recall writes no memory: returned items go to the
//! exposure log only (Spec §66.8), which is not cognition.
mod entity;

use super::*;
use crate::{
    kip,
    payload::StringOr,
    types::{AttentionRecallInput, RecallInput as BrainRecallInput},
};
use anda_kip::memory::binding::{
    AttentionItem, AttentionKind, Briefing, ChannelState, Channels, Coverage, Details,
    EpistemicStatus, ItemRole, MemoryItem, RecallInput, RecallMode, Standing,
};
use futures::StreamExt;
use object_store::PutMode;
use serde_json::Map;
use std::{collections::HashMap, time::Duration};

/// The most rows one channel read returns; one more marks it truncated.
const CHANNEL_LIMIT: usize = 32;
/// The most search candidates an approximate channel considers.
const SEARCH_LIMIT: usize = 8;
/// The most items a briefing carries (schema bound).
const MAX_ITEMS: usize = 128;
/// The attention page a briefing carries.
const ATTENTION_PAGE: usize = 20;
/// The output budget an expansion gets when it names none.
const EXPANSION_OUTPUT_TOKENS: u64 = 65_536;

/// A briefing as retained behind its `basis_ref`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedRecall {
    namespace: String,
    snapshot_seq: u64,
    scope: ResolvedScope,
    /// The ProjectionBasis the briefing's beliefs were read under.
    basis: Json,
    /// The RecallCoverage, with its per-channel RecallPlans.
    coverage: Json,
    /// Each item's ref and the element versions it was built from.
    items: Vec<(String, Vec<(String, u64)>)>,
    created_at: u64,
}

/// One candidate before budgeting: the wire item and the elements behind it.
struct Candidate {
    item: MemoryItem,
    pins: Vec<(String, u64)>,
    /// Required constraints and warnings are kept whatever the budget.
    required: bool,
}

/// The per-channel outcome of the host's reads.
#[derive(Clone, Copy)]
struct Plan {
    exact: bool,
    complete: bool,
    truncation: Option<&'static str>,
}

impl Plan {
    fn exact(truncated: bool) -> Self {
        Self {
            exact: true,
            complete: !truncated,
            truncation: truncated.then_some("page_limit"),
        }
    }
    fn approximate(ok: bool) -> Self {
        Self {
            exact: false,
            complete: ok,
            truncation: (!ok).then_some("unsupported"),
        }
    }
    fn failed(reason: &'static str) -> Self {
        Self {
            exact: true,
            complete: false,
            truncation: Some(reason),
        }
    }
    fn state(&self) -> ChannelState {
        if self.complete {
            ChannelState::Complete
        } else {
            ChannelState::Incomplete
        }
    }
}

type RowKey = (String, Option<u64>);

/// Host reads one briefing already made. Every read of a briefing is at the
/// same snapshot, scope and world time, so repeating one cannot answer
/// differently; the cache only saves the round trip.
#[derive(Default)]
struct ReadCache {
    /// By element id and `AS OF` sequence; `None` is a row the Space lacks.
    rows: parking_lot::Mutex<HashMap<RowKey, Option<Json>>>,
    beliefs: parking_lot::Mutex<HashMap<String, Json>>,
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max.saturating_sub(3);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn nonblank(text: String, fallback: &str) -> String {
    if text.trim().is_empty() {
        fallback.to_string()
    } else {
        truncate(&text, 4096)
    }
}

fn status_of(value: &str) -> EpistemicStatus {
    match value {
        "accepted" => EpistemicStatus::Accepted,
        "rejected" => EpistemicStatus::Rejected,
        "contested" => EpistemicStatus::Contested,
        "uncertain" => EpistemicStatus::Uncertain,
        _ => EpistemicStatus::Insufficient,
    }
}

use crate::assess::local_symbol_name as local;

/// The scope a Concept was formed in, from its MemoryScope Facet.
fn concept_scope(row: &Json) -> (Option<String>, Vec<String>) {
    let facets = row.get("facets").and_then(Json::as_object);
    let scope = facets.and_then(|facets| {
        facets
            .iter()
            .find(|(name, _)| local(name) == "MemoryScope")
            .map(|(_, value)| value)
    });
    let Some(scope) = scope else {
        return (None, vec![]);
    };
    let task = scope["task_ref"].as_str().map(str::to_string);
    let contexts = scope["context_refs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .map(str::to_string)
        .collect();
    (task, contexts)
}

fn reference_id(value: &Json) -> Option<&str> {
    value.as_str().or_else(|| value["id"].as_str())
}

fn is_partial_kip_batch(output: Option<&Json>) -> bool {
    output.is_some_and(|v| {
        v.get("kip").and_then(Json::as_str) == Some("2.0")
            && v.get("status").and_then(Json::as_str) == Some("partial")
    })
}

/// Walks successful tool outputs for `BELIEF` / `BELIEF SLOT` projection
/// objects carrying a `proposition_id` with an active (`accepted` or
/// `contested`) status so `memory_recall` still emits human-readable Fact
/// items even when `RecallAgent` uses `BELIEF SLOT` without raw `FIND(?a)`.
fn collect_projected_propositions(value: &Json, visit: &mut impl FnMut(&str)) {
    match value {
        Json::Array(items) => {
            for item in items {
                collect_projected_propositions(item, visit);
            }
        }
        Json::Object(map) => {
            if map.get("error").is_some_and(|e| !e.is_null())
                || map.get("status").and_then(Json::as_str) == Some("failed")
            {
                return;
            }
            if map.contains_key("kip") {
                if map.get("kip").and_then(Json::as_str) != Some("2.0")
                    || !matches!(
                        map.get("status").and_then(Json::as_str),
                        Some("succeeded" | "partial")
                    )
                {
                    return;
                }
                if let Some(Json::Array(results)) = map.get("results") {
                    for result in results {
                        if result.get("status").and_then(Json::as_str) == Some("succeeded") {
                            collect_projected_propositions(result, visit);
                        }
                    }
                }
                return;
            }
            if let Some(Json::String(prop_id)) = map.get("proposition_id")
                && prop_id.starts_with("P-")
                && matches!(
                    map.get("status").and_then(Json::as_str),
                    Some("accepted" | "contested")
                )
            {
                visit(prop_id);
            }
            for child in map.values() {
                collect_projected_propositions(child, visit);
            }
        }
        _ => {}
    }
}

fn version_of(row: &Json) -> u64 {
    row["_system"]["version"].as_u64().unwrap_or(0)
}

/// Why a derived artifact needs a caveat, if it does (Spec §57.6).
fn dependency_caveat(row: &Json) -> Option<String> {
    let validity = &row["_system"]["dependency_validity"];
    let status = validity
        .get("status")
        .and_then(Json::as_str)
        .or_else(|| validity.as_str())?;
    matches!(status, "needs_review" | "unverifiable").then(|| status.to_string())
}

fn is_sole_missing_basis_reason(validity: &Json) -> bool {
    validity["reasons"].as_array().is_some_and(|reasons| {
        reasons.len() == 1
            && reasons[0].as_str() == Some("exact producing DependencyBasis unavailable")
    })
}

impl Space {
    async fn rows(&self, request: anda_kip::Request) -> Result<Vec<Json>, KipError> {
        Ok(self.live_rows(request, None).await?.unwrap_or_default())
    }

    /// Rows of a live read, only while the Space still stands at `snapshot`:
    /// `SEARCH` has no historical index to fall back to.
    async fn rows_at(
        &self,
        request: anda_kip::Request,
        snapshot: Option<u64>,
    ) -> Result<Vec<Json>, KipError> {
        self.live_rows(request, snapshot).await?.ok_or_else(|| {
            KipError::unsupported_capability("the search index is unavailable at this snapshot")
        })
    }

    /// Rows of one read at a briefing's snapshot. `request` builds the read
    /// from its time clause, which is empty for a live read.
    ///
    /// `AS OF SEQ` rebuilds its candidates from the version log even at the
    /// current sequence, so its cost grows with everything the Space ever
    /// recorded. While the Space still stands at the snapshot the indexes
    /// answer the same thing; only a Space that moved on reads the log.
    async fn rows_as_of(
        &self,
        as_of: Option<u64>,
        request: impl Fn(&str) -> anda_kip::Request + Send,
    ) -> Result<Vec<Json>, KipError> {
        let Some(seq) = as_of else {
            return self.rows(request("")).await;
        };
        if self.memory_seq().await? == seq
            && let Some(rows) = self.live_rows(request(""), as_of).await?
        {
            return Ok(rows);
        }
        self.rows(request(&format!(" AS OF SEQ {seq}"))).await
    }

    /// Rows of one read, or `None` when it did not answer at `snapshot`.
    async fn live_rows(
        &self,
        request: anda_kip::Request,
        snapshot: Option<u64>,
    ) -> Result<Option<Vec<Json>>, KipError> {
        let response = self
            .execute_kip_readonly(request)
            .await
            .map_err(kip_error)?;
        if !kip::succeeded(&response) {
            return Err(kip::response_error(&response, "read failed"));
        }
        // A commit can race a separate sequence check, so validate the read
        // itself before caching or exposing any row.
        if snapshot.is_some()
            && response
                .results
                .first()
                .and_then(|r| r.context.as_ref())
                .and_then(|c| c.snapshot_seq)
                != snapshot
        {
            return Ok(None);
        }
        Ok(Some(
            kip::ok_result(&response)
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default(),
        ))
    }

    /// One element's current row, when this Space holds it.
    async fn element_row(&self, id: &str, as_of: Option<u64>) -> Option<Json> {
        let kind = id.parse::<ElementId>().ok()?.kind;
        let pattern = kip::element_id_pattern(kind);
        self.rows_as_of(as_of, |at| {
            kip::request_with(
                format!("FIND(?e) WHERE {{ {pattern} }}{at} LIMIT 1"),
                kip::param("id", id),
            )
        })
        .await
        .ok()?
        .into_iter()
        .next()
    }

    /// [`Self::element_row`] through one briefing's [`ReadCache`].
    async fn cached_row(&self, cache: &ReadCache, id: &str, as_of: Option<u64>) -> Option<Json> {
        let key = (id.to_string(), as_of);
        if let Some(row) = cache.rows.lock().get(&key) {
            return row.clone();
        }
        let row = self.element_row(id, as_of).await;
        cache.rows.lock().insert(key, row.clone());
        row
    }

    /// Distinguishes genuine derived artifacts (consolidated from upstream
    /// mutable Assertions/Concepts or carrying a `DependencyBasis`) from
    /// first-hand `Insight`s directly extracted by Formation from intact raw
    /// `Evidence`. Any actual `"needs_review"` state or upstream mutable
    /// premise without `DependencyBasis` continues to raise a caveat.
    async fn effective_dependency_caveat(
        &self,
        cache: &ReadCache,
        row: &Json,
        as_of: Option<u64>,
    ) -> Option<String> {
        let status = dependency_caveat(row)?;
        if status != "unverifiable" {
            return Some(status);
        }
        let validity = &row["_system"]["dependency_validity"];
        let is_insight =
            row["kind"] == "concept" && row["schema_ref"].as_str().map(local) == Some("Insight");
        if !is_insight
            || row["_system"]["state"] != "active"
            || row["_system"]["recording_validity"]["status"] == "invalidated"
            || !is_sole_missing_basis_reason(validity)
        {
            return Some(status);
        }
        if let Some(structural) = row["structural"].as_object() {
            for (edge, targets) in structural {
                if local(edge) == "derived_from"
                    && targets
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(reference_id)
                        .any(|r| !r.starts_with("E-"))
                {
                    return Some(status);
                }
            }
        }
        let Some(id) = row["id"].as_str() else {
            return Some(status);
        };
        let Ok(activities) = self
            .rows_as_of(as_of, |at| {
                kip::request_with(
                    format!(
                        "FIND(?x) WHERE {{ ?x ACTIVITY {{}} STRUCTURAL (?x, \"outputs\", :target) }}{at} LIMIT 16"
                    ),
                    kip::param("target", json!({"id": id})),
                )
            })
            .await
        else {
            return Some(status);
        };
        if activities.len() >= 16 {
            return Some(status);
        }

        let mut evidence_ids: Vec<String> = row["governance"]["authority_lineage"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Json::as_str)
            .filter(|r| r.starts_with("E-"))
            .map(str::to_string)
            .collect();

        for act in &activities {
            let class = act["activity_class"].as_str().unwrap_or("");
            if !matches!(class, "extraction" | "reflection") {
                return Some(status);
            }
            if act["facets"]
                .as_object()
                .is_some_and(|f| f.keys().any(|k| local(k) == "DependencyBasis"))
            {
                return Some(status);
            }
            for input in act["inputs"].as_array().into_iter().flatten() {
                let Some(inp_id) = reference_id(input) else {
                    return Some(status);
                };
                if !inp_id.starts_with("E-") {
                    return Some(status);
                }
                if !evidence_ids.iter().any(|e| e == inp_id) {
                    evidence_ids.push(inp_id.to_string());
                }
            }
        }

        // No source to check is not a source that checked out.
        if evidence_ids.is_empty() {
            return Some(status);
        }
        for ev_id in &evidence_ids {
            let Some(ev) = self.cached_row(cache, ev_id, as_of).await else {
                return Some("unverifiable".to_string());
            };
            if ev["kind"] != "evidence" {
                return Some("unverifiable".to_string());
            }
            if ev["_system"]["state"] != "active"
                || ev["lifecycle"]["status"] == "corrected"
                || ev["status"] == "corrected"
                || ev["_system"]["recording_validity"]["status"] == "invalidated"
            {
                return Some("needs_review".to_string());
            }
        }
        None
    }

    /// Whether every read of a pass still answers the same, so that the prose
    /// written from them holds for the Space as it stands now.
    ///
    /// A Space that is being written to commits during most passes, and few of
    /// those commits touch what the question is about. Asking again costs a
    /// few indexed reads; giving up the answer costs the whole model pass.
    async fn reads_still_hold(&self, trace: &crate::assess::RecallTrace) -> bool {
        let reads: Vec<_> = trace
            .tools
            .iter()
            .map(|tool| self.read_still_holds(tool))
            .collect();
        futures::stream::iter(reads)
            .buffer_unordered(8)
            .all(futures::future::ready)
            .await
    }

    async fn read_still_holds(&self, tool: &crate::assess::ToolTrace) -> bool {
        use anda_engine::memory::{KipArgs, MemoryReadonly};
        use anda_kip::OperationStatus::Succeeded;

        if tool.is_error == Some(true) {
            return true;
        }
        match tool.name.as_str() {
            MemoryReadonly::NAME => {}
            // Neither the protocol reference nor the wiki moves with the graph.
            crate::kip_reference::KipReferenceTool::NAME => return true,
            #[cfg(feature = "wiki")]
            crate::wiki::WikiSearchTool::NAME | crate::wiki::WikiReadTool::NAME => return true,
            _ => return false,
        }
        let Some(before) = tool
            .output
            .as_ref()
            .and_then(|output| anda_kip::Response::deserialize(output).ok())
        else {
            return false;
        };
        // A read that failed gave the answer nothing to go stale.
        if before.results.iter().all(|read| read.status != Succeeded) {
            return true;
        }
        let Some(request) = KipArgs::deserialize(&tool.args)
            .ok()
            .and_then(|args| args.into_readonly_request().ok())
            // Bound to the old snapshot, it would repeat itself.
            .filter(|request| request.read.is_none())
        else {
            return false;
        };
        let Ok(now) = self.execute_kip_readonly(request).await else {
            return false;
        };
        before.results.len() == now.results.len()
            && before
                .results
                .iter()
                .zip(&now.results)
                .all(|(before, now)| {
                    before.status != Succeeded
                        || (now.status == Succeeded
                        // A later page continues at the first page's snapshot.
                        && now.context.as_ref().is_none_or(|c| c.cursor.is_none())
                        && before.next_cursor.is_some() == now.next_cursor.is_some()
                        && before.result.as_ref().map(without_coordinates)
                            == now.result.as_ref().map(without_coordinates))
                })
    }

    async fn endpoint_text(
        &self,
        cache: &ReadCache,
        value: &Json,
        scope: &ResolvedScope,
        as_of: Option<u64>,
    ) -> String {
        if let Some(id) = value.get("id").and_then(Json::as_str) {
            if let Some(row) = self.cached_row(cache, id, as_of).await {
                let (task, contexts) = concept_scope(&row);
                if scope.admits(task.as_deref(), &contexts)
                    && let Some(name) = row["name"].as_str()
                {
                    return name.to_string();
                }
            }
            return id.to_owned();
        }
        value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string())
    }

    /// [`Self::belief`] through one briefing's [`ReadCache`]: its scope and
    /// times are fixed, so a Proposition's projection is read once.
    async fn cached_belief(
        &self,
        cache: &ReadCache,
        proposition: &str,
        scope: &ResolvedScope,
        valid_at: Option<&str>,
        as_of: Option<u64>,
    ) -> Result<Json, KipError> {
        if let Some(belief) = cache.beliefs.lock().get(proposition) {
            return Ok(belief.clone());
        }
        let belief = self.belief(proposition, scope, valid_at, as_of).await?;
        cache
            .beliefs
            .lock()
            .insert(proposition.to_string(), belief.clone());
        Ok(belief)
    }

    /// Final belief in a Proposition under the request's scope and time.
    async fn belief(
        &self,
        proposition: &str,
        scope: &ResolvedScope,
        valid_at: Option<&str>,
        as_of: Option<u64>,
    ) -> Result<Json, KipError> {
        let mut parameters = Map::from_iter([
            ("id".to_string(), json!(proposition)),
            ("contexts".to_string(), json!(scope.contexts)),
        ]);
        let time = if let Some(at) = valid_at {
            parameters.insert("valid_at".into(), json!(at));
            " FOR TIME :valid_at"
        } else {
            ""
        };
        self.rows_as_of(as_of, |at| {
            kip::request_with(
                format!(
                    "FIND(?b) WHERE {{ ?b BELIEF (id: :id) }}{at}{time} WITH EPISTEMIC \
                     {{purpose: \"memory_recall\", risk: \"low\", context_refs: :contexts}}"
                ),
                parameters.clone(),
            )
        })
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| KipError::internal_error("BELIEF returned no projection"))
    }

    /// A recall (see the module docs).
    pub(crate) async fn memory_recall(
        self: &Arc<Self>,
        namespace: &str,
        request: &Request,
        input: RecallInput,
    ) -> Result<Response, KipError> {
        let budget = request.budget.clone().unwrap_or_default();
        let deadline_ms = budget.deadline_ms.unwrap_or(DEFAULT_DEADLINE_MS);
        let max_tokens = budget.max_output_tokens.unwrap_or(DEFAULT_OUTPUT_TOKENS);
        let started = tokio::time::Instant::now();
        let until = started + Duration::from_millis(deadline_ms);
        let mode = input.mode();
        let entity = input.target_ref.as_deref().filter(|target| {
            input.query.is_none()
                && matches!(
                    mode,
                    RecallMode::Answer | RecallMode::Action | RecallMode::Resume
                )
                && target
                    .parse::<ElementId>()
                    .is_ok_and(|id| id.kind == anda_kip::ElementKind::Concept)
        });
        if let Some(target) = &input.target_ref
            && entity.is_none()
        {
            let briefing = crate::boxed(self.expand(
                namespace,
                target,
                input.detail == Some(wire::RecallDetail::Evidence),
            ))
            .await?;
            // An expansion has its own budget (MI §6).
            let max_tokens = budget.max_output_tokens.unwrap_or(EXPANSION_OUTPUT_TOKENS);
            return self.briefing_response(request, briefing, max_tokens, vec![]);
        }
        let as_of = input.time.as_ref().and_then(|time| time.as_of_seq);
        let valid_at = match input
            .time
            .as_ref()
            .and_then(|time| time.valid_at.as_deref())
        {
            Some(at) => Some(
                anda_kip::timestamp::parse(at, "valid_at")
                    .map(|_| at.to_string())
                    .map_err(|_| {
                        KipError::invalid_request_envelope("valid_at is a KIP timestamp")
                    })?,
            ),
            None => None,
        };
        let scope = self.resolve_scope(request.scope.as_ref(), false).await?;

        // The processing barrier (MI §5): every receipt must be the caller's
        // own; wait until each is available or the deadline passes.
        let mut records = Vec::new();
        for receipt in &input.after {
            records.push(self.intake_record(namespace, receipt).await?);
        }
        let mut after = Vec::new();
        for record in &records {
            let remaining = until.saturating_duration_since(tokio::time::Instant::now());
            let (progress, _) = self
                .wait_settled(record, remaining.as_millis() as u64)
                .await?;
            after.push(progress);
        }
        if let Some(seq) = as_of
            && after
                .iter()
                .any(|p| p.available_seq.is_some_and(|available| available > seq))
        {
            return Err(KipError::precondition_failed(
                "an after receipt is newer than the fixed as_of_seq",
            ));
        }
        let mut snapshot_seq = match as_of {
            Some(seq) => seq,
            None => self.memory_seq().await?,
        };
        let pending_at = |seq: u64| -> Vec<String> {
            after
                .iter()
                .filter(|p| !p.satisfies(seq))
                .map(|p| p.receipt_ref.clone())
                .collect()
        };
        let mut uncertainties: Vec<String> = after
            .iter()
            .filter(|p| p.phase == wire::Phase::Failed)
            .map(|p| {
                format!(
                    "receipt {} failed processing; its source is not in memory: {}",
                    p.receipt_ref,
                    p.reason.as_deref().unwrap_or("no reason recorded")
                )
            })
            .collect();
        for p in after.iter().filter(|p| p.phase == wire::Phase::Recorded) {
            uncertainties.push(format!(
                "receipt {} is still being processed; an answer may not reflect it",
                p.receipt_ref
            ));
        }
        if mode == RecallMode::Attention {
            let page =
                crate::boxed(self.scoped_attention(&scope, input.attention_cursor.clone())).await?;
            let coverage = Coverage::new(
                scope.requested.clone(),
                Channels::all(ChannelState::NotApplicable),
                pending_at(snapshot_seq),
                vec![],
            );
            let basis_ref = crate::boxed(self.retain(
                namespace,
                snapshot_seq,
                &scope,
                json!(null),
                &coverage,
                &[],
            ))
            .await?;
            let briefing = Briefing {
                summary: format!(
                    "{} attention item(s) raised since the cursor. An item is a prompt to think, \
                     never permission to act.",
                    page.0.len()
                ),
                items: vec![],
                uncertainties,
                basis_ref,
                coverage,
                after,
                continuation_ref: None,
                details: None,
                attention: Some(page.0),
                attention_cursor: Some(page.1),
            };
            return self.briefing_response(request, briefing, max_tokens, vec![]);
        }

        let cache = ReadCache::default();
        let deterministic_resume = mode == RecallMode::Resume
            && entity.is_none()
            && input.query.as_deref().is_none_or(|q| q.trim().is_empty());

        // The Recall pass: the model finds what bears on the question. Its
        // prose is used only when every memory it cited is in scope.
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut warnings = Vec::new();
        let mut evidence_plan = Plan::approximate(true);
        let mut entity_basis = None;
        let mut summary = String::new();
        let mut dropped = false;
        if let Some(target) = entity {
            let basis;
            (candidates, evidence_plan, basis) = crate::boxed(self.entity_items(
                &cache,
                target,
                &scope,
                valid_at.as_deref(),
                snapshot_seq,
            ))
            .await?;
            entity_basis = Some(basis);
        } else if let Some(query) = input.query.as_deref().filter(|q| !q.trim().is_empty()) {
            let remaining = until.saturating_duration_since(tokio::time::Instant::now());
            let prompt = recall_prompt(query, mode, &scope, valid_at.as_deref(), as_of, &input);
            let pass = if remaining.is_zero() {
                Err(())
            } else {
                tokio::time::timeout(
                    remaining,
                    crate::boxed(self.query(
                        crate::agents::SELF_USER_ID,
                        StringOr::Value(BrainRecallInput {
                            query: prompt,
                            context: None,
                            budget: None,
                        }),
                    )),
                )
                .await
                .map_err(|_| ())
            };
            // The pass takes seconds and a Space keeps forming memory
            // meanwhile. Without a fixed sequence the briefing reports the
            // Space as the pass left it: the host re-reads everything it
            // returns, so what changed under the pass is dropped below.
            let before_pass = snapshot_seq;
            if as_of.is_none() {
                snapshot_seq = self.memory_seq().await?;
            }
            let as_of = Some(snapshot_seq);
            match pass {
                Ok(Ok(output)) => {
                    let pass_failed = output.failed_reason.is_some();
                    if let Some(reason) = output.failed_reason {
                        evidence_plan = Plan::failed("unsupported");
                        uncertainties.push(format!("the recall pass did not complete: {reason}"));
                    }
                    // The public memory citations intentionally omit Evidence;
                    // scope and summary checks must inspect the full read trace.
                    // Even when a pass hits a turn limit, harvest verified
                    // in-scope reads already completed before stopping (never
                    // adopting unverified prose when `pass_failed` is true).
                    let mut reads = std::collections::BTreeMap::new();
                    let trace = if crate::agents::runner_history_is_complete(&output.chat_history) {
                        Some(crate::assess::RecallTrace::from_messages(
                            &output.chat_history,
                        ))
                    } else if let Some(id) = output.conversation {
                        let conversation = self
                            .recall
                            .conversations
                            .get_conversation(id)
                            .await
                            .map_err(|e| kip_error(e.into()))?;
                        let messages = crate::agents::deserialize_messages(&conversation.messages);
                        Some(crate::assess::RecallTrace::from_messages(&messages))
                    } else {
                        None
                    };
                    // Scalar projections, empty searches and BELIEF results
                    // need not include a versioned element. Rechecking the
                    // elements alone cannot validate prose across a commit.
                    if snapshot_seq != before_pass {
                        dropped = match &trace {
                            Some(trace) => !crate::boxed(self.reads_still_hold(trace)).await,
                            None => true,
                        };
                    }
                    if let Some(trace) = trace {
                        for tool in trace.tools.iter().filter(|t| {
                            t.is_error != Some(true) || is_partial_kip_batch(t.output.as_ref())
                        }) {
                            if let Some(value) = &tool.output {
                                crate::assess::collect_element_objects(value, &mut |id, row| {
                                    reads.insert(id.to_string(), version_of(&json!(row)));
                                });
                                collect_projected_propositions(value, &mut |prop_id| {
                                    reads.entry(prop_id.to_string()).or_insert(0);
                                });
                            }
                        }
                    }
                    // Independent reads, a few at a time, kept in trace order.
                    let (cache, scope, valid_at) = (&cache, &scope, valid_at.as_deref());
                    let cited: Vec<Option<Option<Candidate>>> = futures::stream::iter(reads)
                        .map(|(id, version)| async move {
                            if version > 0
                                && self
                                    .cached_row(cache, &id, as_of)
                                    .await
                                    .as_ref()
                                    .is_none_or(|row| version_of(row) != version)
                            {
                                return Some(None);
                            }
                            crate::boxed(self.cited_item(cache, &id, scope, valid_at, as_of)).await
                        })
                        .buffered(8)
                        .collect()
                        .await;
                    for item in cited {
                        match item {
                            Some(Some(candidate)) => candidates.push(candidate),
                            Some(None) => dropped = true,
                            None => {}
                        }
                    }
                    if !pass_failed && !dropped {
                        summary = output.content;
                    }
                    if pass_failed {
                        dropped = false;
                    }
                }
                Ok(Err(error)) => {
                    evidence_plan = Plan::failed("unsupported");
                    uncertainties.push(format!("the recall pass failed: {error}"));
                }
                Err(_) => {
                    evidence_plan = Plan::failed("deadline");
                    uncertainties.push("the recall pass reached the deadline".into());
                }
            }
        } else {
            evidence_plan = Plan::approximate(false);
        }
        if dropped {
            warnings.push(
                "what the recall pass read changed meanwhile, or was unavailable, invalidated or \
                 out of scope. The summary was replaced with verified items"
                    .to_string(),
            );
        }

        // All host reads and retained pins use this same snapshot. Search is
        // permitted only while the live index still corresponds to it.
        let as_of = Some(snapshot_seq);
        let pending = pending_at(snapshot_seq);

        // Host channels (plus deterministic resume anchors and scoped attention
        // when requested): independent reads, run together in one parallel wave.
        let query = input.query.clone().unwrap_or_default();
        let resume_fut = async {
            if deterministic_resume {
                Some(
                    crate::boxed(self.resume_items(
                        &cache,
                        &scope,
                        valid_at.as_deref(),
                        snapshot_seq,
                    ))
                    .await,
                )
            } else {
                None
            }
        };
        let attention_fut = async {
            if mode == RecallMode::Resume {
                Some(
                    crate::boxed(self.scoped_attention(&scope, input.attention_cursor.clone()))
                        .await,
                )
            } else {
                None
            }
        };
        let (
            resume_out,
            (constraint_items, constraints_plan),
            (commitment_items, commitments_plan),
            ((failure_items, failures_plan), (experience_items, experiences_plan)),
            (skill_items, skills_plan),
            attention_out,
        ) = tokio::join!(
            resume_fut,
            crate::boxed(self.exact_channel(
                &cache,
                "FIND(?c) WHERE { ?c {type: \"Insight\"} FILTER(?c.attributes.insight_class == \"constraint\") }",
                &scope,
                as_of,
            )),
            crate::boxed(self.exact_channel(
                &cache,
                "FIND(?c) WHERE { ?c {type: \"Commitment\"} FILTER(IN(?c.attributes.status, [\"pending\", \"blocked\"])) }",
                &scope,
                as_of,
            )),
            crate::boxed(self.experience_channels(&cache, &query, &scope, as_of)),
            crate::boxed(self.search_channel(&cache, &query, "Skill", None, &scope, as_of)),
            attention_fut,
        );
        if let Some(res) = resume_out {
            let (res_candidates, plan, basis) = res?;
            candidates = res_candidates;
            evidence_plan = plan;
            entity_basis = basis;
            summary = format!("Scoped resume briefing at snapshot {snapshot_seq}.");
        }
        let attention = match attention_out {
            Some(res) => Some(res?),
            None => None,
        };
        for channel in [
            constraint_items,
            commitment_items,
            failure_items,
            experience_items,
            skill_items,
        ] {
            for candidate in channel {
                if !candidates.iter().any(|c| c.pins == candidate.pins) {
                    candidates.push(candidate);
                }
            }
        }

        // Dependencies: every returned derived item's own validity, checked concurrently.
        let caveat_checks = candidates.iter().map(|candidate| {
            let pins = candidate.pins.clone();
            let cache = &cache;
            async move {
                let mut warnings_for = Vec::new();
                for (id, _) in &pins {
                    if let Some(row) = self.cached_row(cache, id, as_of).await
                        && let Some(status) =
                            crate::boxed(self.effective_dependency_caveat(cache, &row, as_of)).await
                    {
                        warnings_for.push((id.clone(), version_of(&row), status));
                    }
                }
                warnings_for
            }
        });
        let all_caveats = futures::future::join_all(caveat_checks).await;
        let mut unverified = Vec::new();
        let mut dependency_warnings = Vec::new();
        for (candidate, warnings_for) in candidates.iter_mut().zip(all_caveats) {
            let candidate_invalid = !warnings_for.is_empty();
            for (id, ver, status) in warnings_for {
                let note = format!(
                    "{id} depends on memory that changed ({status}); review before relying on it"
                );
                unverified.push(note.clone());
                dependency_warnings.push(Candidate {
                    item: MemoryItem {
                        reference: String::new(),
                        text: note,
                        role: ItemRole::Warning,
                        epistemic_status: EpistemicStatus::Uncertain,
                        evidence_refs: vec![id.clone()],
                        action_eligible: false,
                        standing: None,
                    },
                    pins: vec![(id, ver)],
                    required: true,
                });
            }
            if candidate_invalid
                && candidate
                    .pins
                    .first()
                    .is_some_and(|(id, _)| id.starts_with("C-"))
                && matches!(candidate.item.role, ItemRole::Fact | ItemRole::Constraint)
            {
                candidate.item.epistemic_status = EpistemicStatus::Uncertain;
            }
        }
        candidates.extend(dependency_warnings);
        if mode == RecallMode::Action {
            for candidate in &candidates {
                if matches!(
                    candidate.item.epistemic_status,
                    EpistemicStatus::Contested
                        | EpistemicStatus::Uncertain
                        | EpistemicStatus::Insufficient
                ) && matches!(candidate.item.role, ItemRole::Fact | ItemRole::Constraint)
                {
                    unverified.push(format!(
                        "{} is {:?}, not accepted",
                        candidate
                            .pins
                            .first()
                            .map(|p| p.0.as_str())
                            .unwrap_or("an item"),
                        candidate.item.epistemic_status
                    ));
                }
            }
        }
        if candidates.is_empty() && input.query.is_some() {
            uncertainties.push(
                "no recorded memory answers this; the basis is insufficient, which is not a no"
                    .into(),
            );
        }

        let plans = [
            ("constraints", constraints_plan),
            ("commitments", commitments_plan),
            ("dependencies", Plan::exact(false)),
            ("failures", failures_plan),
            ("experiences", experiences_plan),
            ("skills", skills_plan),
            ("evidence", evidence_plan),
        ];
        // Budget: required items stay; optional ones go lowest-value first.
        if deterministic_resume {
            candidates.sort_by_key(|c| (!c.required, resume_priority_rank(c)));
        } else {
            candidates.sort_by_key(|c| (!c.required, role_rank(c.item.role)));
        }
        candidates.truncate(MAX_ITEMS);
        let basis = match entity_basis {
            Some(basis) => basis,
            None => {
                crate::boxed(self.basis_for(
                    &cache,
                    &candidates,
                    &scope,
                    valid_at.as_deref(),
                    as_of,
                ))
                .await
            }
        };
        let summary_for = |kept: usize, summary_cap: usize| {
            if !summary.trim().is_empty() {
                return truncate(&summary, summary_cap);
            }
            if kept == 0 && !candidates.is_empty() {
                return "Memory items did not fit the output budget.".to_string();
            }
            let lines: Vec<String> = candidates[..kept]
                .iter()
                .take(12)
                .map(|c| {
                    if c.item.role == ItemRole::Fact {
                        format!("- [{}] {}", c.item.epistemic_status.as_str(), c.item.text)
                    } else {
                        format!("- {}", c.item.text)
                    }
                })
                .collect();
            nonblank(
                lines.join("\n"),
                "No recorded memory bears on this in scope.",
            )
        };
        let basis_id = format!("basis-{}", hex_id());
        // Required items sort first, so a briefing keeps a prefix of the
        // candidates; every optional item past it marks its channel truncated
        // by the budget.
        let briefing_of = |kept: usize, summary_cap: usize| {
            let mut plans = plans;
            for removed in &candidates[kept..] {
                let channel = match removed.item.role {
                    ItemRole::Experience => "experiences",
                    ItemRole::Procedure => "skills",
                    _ => "evidence",
                };
                for (name, plan) in plans.iter_mut() {
                    if *name == channel {
                        plan.complete = false;
                        plan.truncation = Some("budget");
                    }
                }
            }
            let coverage = Coverage::new(
                scope.requested.clone(),
                channels_of(&plans),
                pending.clone(),
                unverified.clone(),
            );
            let items = candidates[..kept]
                .iter()
                .enumerate()
                .map(|(index, candidate)| {
                    let mut item = candidate.item.clone();
                    item.reference = format!("{basis_id}:{index}");
                    item.action_eligible = coverage.action_eligible
                        && item.epistemic_status == EpistemicStatus::Accepted
                        && matches!(item.role, ItemRole::Fact | ItemRole::Constraint);
                    item
                })
                .collect();
            let briefing = Briefing {
                summary: summary_for(kept, summary_cap),
                items,
                uncertainties: dedup(uncertainties.clone()),
                basis_ref: basis_id.clone(),
                coverage,
                after: after.clone(),
                continuation_ref: None,
                details: None,
                attention: attention.as_ref().map(|page| page.0.clone()),
                attention_cursor: attention.as_ref().map(|page| page.1.clone()),
            };
            (briefing, plans)
        };
        let fitting_at =
            |kept: usize, summary_cap: usize| -> Result<Option<(Briefing, _)>, KipError> {
                let (briefing, plans) = briefing_of(kept, summary_cap);
                Ok((count_tokens(&briefing)? <= max_tokens as usize).then_some((briefing, plans)))
            };
        let required = candidates.iter().take_while(|c| c.required).count();
        // When the model produced a verbose narrative `summary`, compact that
        // prose first before dropping structured channel items (which would
        // mark channels incomplete and forfeit `action_eligible`).
        let mut selected = None;
        if !summary.trim().is_empty() {
            for cap in [4096, 1536, 640, 256] {
                if let Some(pair) = fitting_at(candidates.len(), cap)? {
                    selected = Some((candidates.len(), pair));
                    break;
                }
            }
        }
        let fallback_cap = if !summary.trim().is_empty() && selected.is_none() {
            512
        } else {
            4096
        };
        let fitting = |kept: usize| fitting_at(kept, fallback_cap);
        let Some((kept, (mut briefing, plans))) = (match selected {
            Some(found) => Some(found),
            None => crate::recall_budget::longest_fitting(required, candidates.len(), fitting)?,
        }) else {
            return Err(KipError::result_limit_exceeded(format!(
                "the required constraints, warnings and coverage need more than {max_tokens} \
                 tokens under {}",
                crate::recall_budget::TOKENIZER
            )));
        };
        candidates.truncate(kept);
        if deterministic_resume && kept > 1 {
            balance_resume_candidates(&mut candidates);
            briefing.items = candidates
                .iter()
                .enumerate()
                .map(|(index, candidate)| {
                    let mut item = candidate.item.clone();
                    item.reference = format!("{basis_id}:{index}");
                    item.action_eligible = briefing.coverage.action_eligible
                        && item.epistemic_status == EpistemicStatus::Accepted
                        && matches!(item.role, ItemRole::Fact | ItemRole::Constraint);
                    item
                })
                .collect();
        }
        let pins: Vec<(String, Vec<(String, u64)>)> = briefing
            .items
            .iter()
            .zip(&candidates)
            .map(|(item, c)| (item.reference.clone(), c.pins.clone()))
            .collect();
        let basis_ref = crate::boxed(self.retain_as(
            &basis_id,
            namespace,
            snapshot_seq,
            &scope,
            basis,
            &briefing.coverage,
            &pins,
            &plans,
            entity,
        ))
        .await?;
        briefing.basis_ref = basis_ref;
        crate::boxed(self.record_exposure(&briefing, &candidates, snapshot_seq)).await;
        self.briefing_response(request, briefing, max_tokens, warnings)
    }

    /// Turns one cited element into a briefing item. `None` when it is not
    /// memory a briefing reports; `Some(None)` when it is out of scope.
    async fn cited_item(
        &self,
        cache: &ReadCache,
        id: &str,
        scope: &ResolvedScope,
        valid_at: Option<&str>,
        as_of: Option<u64>,
    ) -> Option<Option<Candidate>> {
        let parsed: ElementId = id.parse().ok()?;
        let Some(row) = self.cached_row(cache, id, as_of).await else {
            return Some(None);
        };
        if row["_system"]["state"] != "active" {
            return Some(None);
        }
        match parsed.kind {
            anda_kip::ElementKind::Assertion => {
                if row["_system"]["recording_validity"]["status"] == "invalidated" {
                    return Some(None);
                }
                let contexts: Vec<String> = row["context_refs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(reference_id)
                    .map(str::to_string)
                    .collect();
                if !scope.admits(None, &contexts) {
                    return Some(None);
                }
                let proposition =
                    reference_id(&row["proposition"]).or_else(|| row["proposition_id"].as_str())?;
                let prop = self.cached_row(cache, proposition, as_of).await?;
                let belief = self
                    .cached_belief(cache, proposition, scope, valid_at, as_of)
                    .await
                    .ok()?;
                let (actor, subject, object) = tokio::join!(
                    self.endpoint_text(cache, &row["asserted_by"], scope, as_of),
                    self.endpoint_text(cache, &prop["subject"], scope, as_of),
                    self.endpoint_text(cache, &prop["object"], scope, as_of),
                );
                let predicate = prop["predicate_ref"].as_str().map(local).unwrap_or("?");
                Some(Some(Candidate {
                    item: MemoryItem {
                        reference: String::new(),
                        text: truncate(
                            &format!("{subject} · {predicate} · {object} (claimed by {actor})"),
                            4096,
                        ),
                        role: ItemRole::Fact,
                        epistemic_status: status_of(belief["status"].as_str().unwrap_or("")),
                        evidence_refs: row["evidence"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(reference_id)
                            .take(32)
                            .map(str::to_string)
                            .collect(),
                        action_eligible: false,
                        standing: None,
                    },
                    pins: vec![
                        (id.to_string(), version_of(&row)),
                        (proposition.to_string(), version_of(&prop)),
                    ],
                    required: false,
                }))
            }
            anda_kip::ElementKind::Proposition => {
                // A tuple is content too: it belongs to this scope only when
                // one of its claims does.
                let claims = self
                    .rows_as_of(as_of, |at| {
                        kip::request_with(
                            format!(
                                "FIND(?a) WHERE {{ ?p PROPOSITION (id: :id) \
                                 ?a ASSERTION {{proposition: ?p}} }}{at} LIMIT 64"
                            ),
                            kip::param("id", id),
                        )
                    })
                    .await
                    .ok()?;
                let in_scope = claims.iter().any(|claim| {
                    if claim["_system"]["state"] != "active"
                        || claim["_system"]["recording_validity"]["status"] == "invalidated"
                    {
                        return false;
                    }
                    let contexts: Vec<String> = claim["context_refs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r.as_str().or_else(|| r["id"].as_str()))
                        .map(str::to_string)
                        .collect();
                    scope.admits(None, &contexts)
                });
                if !in_scope {
                    return Some(None);
                }
                let belief = self
                    .cached_belief(cache, id, scope, valid_at, as_of)
                    .await
                    .ok()?;
                let status = status_of(belief["status"].as_str().unwrap_or(""));
                if status == EpistemicStatus::Insufficient {
                    return None;
                }
                let evidence: Vec<String> = belief["support"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["assertion_id"].as_str().or_else(|| a["id"].as_str()))
                    .map(str::to_string)
                    .take(32)
                    .collect();
                let (subject, object) = tokio::join!(
                    self.endpoint_text(cache, &row["subject"], scope, as_of),
                    self.endpoint_text(cache, &row["object"], scope, as_of),
                );
                let predicate = row["predicate_ref"].as_str().map(local).unwrap_or("?");
                Some(Some(Candidate {
                    item: MemoryItem {
                        reference: String::new(),
                        text: truncate(&format!("{subject} · {predicate} · {object}"), 4096),
                        role: ItemRole::Fact,
                        epistemic_status: status,
                        evidence_refs: evidence,
                        action_eligible: false,
                        standing: None,
                    },
                    pins: vec![(id.to_string(), version_of(&row))],
                    required: false,
                }))
            }
            anda_kip::ElementKind::Concept => {
                let (task, contexts) = concept_scope(&row);
                if !scope.admits(task.as_deref(), &contexts) {
                    return Some(None);
                }
                concept_item(&row, false, false, self.serves_learning_standing()).map(Some)
            }
            anda_kip::ElementKind::Evidence => {
                let (task, contexts) = concept_scope(&row);
                if !scope.admits(task.as_deref(), &contexts) {
                    return Some(None);
                }
                Some(Some(Candidate {
                    item: MemoryItem {
                        reference: String::new(),
                        text: truncate(&format!("Source: {}", row["payload"]), 4096),
                        role: ItemRole::Source,
                        epistemic_status: EpistemicStatus::NotApplicable,
                        evidence_refs: vec![id.to_string()],
                        action_eligible: false,
                        standing: None,
                    },
                    pins: vec![(id.to_string(), version_of(&row))],
                    required: false,
                }))
            }
            anda_kip::ElementKind::Activity => None,
        }
    }

    /// An exact channel: every matching Concept in scope, up to the page.
    async fn exact_channel(
        &self,
        cache: &ReadCache,
        command: &str,
        scope: &ResolvedScope,
        as_of: Option<u64>,
    ) -> (Vec<Candidate>, Plan) {
        let rows = match self
            .rows_as_of(as_of, |at| {
                kip::request(format!(
                    "{command}{at} ORDER BY ?c._system.space_seq DESC LIMIT {}",
                    CHANNEL_LIMIT + 1
                ))
            })
            .await
        {
            Ok(rows) => rows,
            Err(_) => return (vec![], Plan::failed("unsupported")),
        };
        let truncated = rows.len() > CHANNEL_LIMIT;
        let mut items = Vec::new();
        let learning_standing = self.serves_learning_standing();
        for row in rows.into_iter().take(CHANNEL_LIMIT) {
            // The dependency check reads these same rows at this snapshot.
            if let Some(id) = row["id"].as_str() {
                cache
                    .rows
                    .lock()
                    .insert((id.to_string(), as_of), Some(row.clone()));
            }
            let (task, contexts) = concept_scope(&row);
            if !scope.admits(task.as_deref(), &contexts) {
                continue;
            }
            if let Some(candidate) = concept_item(&row, true, false, learning_standing) {
                items.push(candidate);
            }
        }
        (items, Plan::exact(truncated))
    }

    /// Runs `failures` and `experiences` together: when `query` is non-empty,
    /// one `SEARCH CONCEPT` over `Experience` serves both channels instead of
    /// searching the same index twice.
    async fn experience_channels(
        &self,
        cache: &ReadCache,
        query: &str,
        scope: &ResolvedScope,
        as_of: Option<u64>,
    ) -> ((Vec<Candidate>, Plan), (Vec<Candidate>, Plan)) {
        if query.trim().is_empty() {
            return tokio::join!(
                self.search_channel(cache, query, "Experience", Some(true), scope, as_of),
                self.search_channel(cache, query, "Experience", Some(false), scope, as_of),
            );
        }
        let command = format!(
            "FIND(?c) WHERE {{ ?c SEARCH CONCEPT :query WITH TYPE \"Experience\" LIMIT {} }} LIMIT {}",
            SEARCH_LIMIT * 4,
            SEARCH_LIMIT * 4,
        );
        let rows = match self
            .rows_at(
                kip::request_with(command, kip::param("query", query)),
                as_of,
            )
            .await
        {
            Ok(rows) => rows,
            Err(_) => {
                return (
                    (vec![], Plan::approximate(false)),
                    (vec![], Plan::approximate(false)),
                );
            }
        };
        let mut failures = Vec::new();
        let mut experiences = Vec::new();
        let learning_standing = self.serves_learning_standing();
        for row in rows {
            if let Some(id) = row["id"].as_str() {
                cache
                    .rows
                    .lock()
                    .insert((id.to_string(), as_of), Some(row.clone()));
            }
            let status = row["attributes"]["outcome_status"].as_str();
            let is_failure = matches!(status, Some("failure" | "aborted"));
            let is_experience = matches!(status, Some("success" | "partial" | "unknown"));
            if !is_failure && !is_experience {
                continue;
            }
            let (task, contexts) = concept_scope(&row);
            if !scope.admits(task.as_deref(), &contexts) {
                continue;
            }
            if is_failure && failures.len() < SEARCH_LIMIT {
                if let Some(candidate) = concept_item(&row, false, false, learning_standing) {
                    failures.push(candidate);
                }
            } else if is_experience
                && experiences.len() < SEARCH_LIMIT
                && let Some(candidate) = concept_item(&row, false, false, learning_standing)
            {
                experiences.push(candidate);
            }
        }
        let failures_unserved = self
            .memory_interface
            .conformance
            .unserved_failures_channel
            .load(Ordering::Relaxed);
        let plan = Plan::approximate(true);
        let failures_out = if failures_unserved {
            (vec![], Plan::failed("unsupported"))
        } else {
            (failures, plan)
        };
        (failures_out, (experiences, plan))
    }

    /// An approximate channel: a bounded search for the question. A declared
    /// bounded plan may complete; it never claims semantic exhaustiveness.
    async fn search_channel(
        &self,
        cache: &ReadCache,
        query: &str,
        type_name: &str,
        failures: Option<bool>,
        scope: &ResolvedScope,
        as_of: Option<u64>,
    ) -> (Vec<Candidate>, Plan) {
        if failures == Some(true)
            && self
                .memory_interface
                .conformance
                .unserved_failures_channel
                .load(Ordering::Relaxed)
        {
            return (vec![], Plan::failed("unsupported"));
        }
        let filter = match failures {
            Some(true) => " FILTER(IN(?c.attributes.outcome_status, [\"failure\", \"aborted\"]))",
            Some(false) => {
                " FILTER(IN(?c.attributes.outcome_status, [\"success\", \"partial\", \"unknown\"]))"
            }
            None => "",
        };
        let rows = if query.trim().is_empty() {
            let read = self.rows_as_of(as_of, |at| {
                kip::request(format!(
                    "FIND(?c) WHERE {{ ?c {{type: \"{type_name}\"}}{filter} }}{at} \
                     ORDER BY ?c._system.updated_at DESC LIMIT {}",
                    SEARCH_LIMIT + 1
                ))
            });
            match read.await {
                Ok(rows) => rows,
                Err(_) => return (vec![], Plan::failed("unsupported")),
            }
        } else {
            let command = format!(
                "FIND(?c) WHERE {{ ?c SEARCH CONCEPT :query WITH TYPE \"{type_name}\" \
                 LIMIT {}{filter} }} LIMIT {SEARCH_LIMIT}",
                SEARCH_LIMIT * 2
            );
            let search = kip::request_with(command, kip::param("query", query));
            match self.rows_at(search, as_of).await {
                Ok(rows) => rows,
                Err(_) => return (vec![], Plan::approximate(false)),
            }
        };
        let plan = if query.trim().is_empty() {
            Plan::exact(rows.len() > SEARCH_LIMIT)
        } else {
            Plan::approximate(true)
        };
        let mut items = Vec::new();
        let learning_standing = self.serves_learning_standing();
        for row in rows.into_iter().take(SEARCH_LIMIT) {
            // `FIND(?c)` already returned the full Concept row at this
            // snapshot; populate `cache.rows` directly instead of issuing an
            // extra single-element `FIND` per hit.
            if let Some(id) = row["id"].as_str() {
                cache
                    .rows
                    .lock()
                    .insert((id.to_string(), as_of), Some(row.clone()));
            }
            let (task, contexts) = concept_scope(&row);
            if !scope.admits(task.as_deref(), &contexts) {
                continue;
            }
            if let Some(candidate) = concept_item(&row, false, false, learning_standing) {
                items.push(candidate);
            }
        }
        (items, plan)
    }

    /// The ProjectionBasis a briefing's beliefs were read under.
    async fn basis_for(
        &self,
        cache: &ReadCache,
        candidates: &[Candidate],
        scope: &ResolvedScope,
        valid_at: Option<&str>,
        as_of: Option<u64>,
    ) -> Json {
        for candidate in candidates {
            for (id, _) in &candidate.pins {
                if id.starts_with("P-")
                    && let Ok(belief) = self.cached_belief(cache, id, scope, valid_at, as_of).await
                    && belief.get("basis").is_some()
                {
                    return belief["basis"].clone();
                }
            }
        }
        // No belief was read: project a tuple no one stored, which answers
        // `insufficient` with the basis it was read under.
        self.rows_as_of(as_of, |at| {
            kip::request(format!(
                "FIND(?b) WHERE {{ ?s {{type: \"Event\", key: \"memory_scope:__basis__\"}} \
                 ?b BELIEF (?s, \"same_as\", ?s) }}{at}"
            ))
        })
        .await
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .map(|belief| belief["basis"].clone())
        .unwrap_or(Json::Null)
    }

    async fn scoped_attention(
        &self,
        scope: &ResolvedScope,
        cursor: Option<String>,
    ) -> Result<(Vec<AttentionItem>, String), KipError> {
        let page = self
            .recall_attention(AttentionRecallInput {
                attention_cursor: cursor,
                limit: Some(ATTENTION_PAGE),
            })
            .await
            .map_err(|error| {
                if error.to_string().contains("cursor") {
                    KipError::new(KipErrorCode::CursorInvalid, error.to_string())
                } else {
                    kip_error(error)
                }
            })?;
        let mut items = Vec::new();
        for item in page.items {
            // A target formed in another task is not this task's attention.
            let mut admitted = true;
            for target in &item.target_refs {
                if let Some(row) = self.element_row(target, None).await {
                    let (task, contexts) = concept_scope(&row);
                    admitted &= scope.admits(task.as_deref(), &contexts);
                }
            }
            if !admitted {
                continue;
            }
            items.push(AttentionItem {
                reference: item.reference,
                kind: if item.kind == "commitment_due" {
                    AttentionKind::CommitmentDue
                } else {
                    AttentionKind::WatchFired
                },
                summary: nonblank(item.summary, "attention raised"),
                raised_seq: item.raised_seq,
                due_at: item.due_at,
                target_refs: item.target_refs,
                priority: item.priority,
            });
        }
        Ok((items, page.attention_cursor))
    }

    /// Retains a briefing's basis for expansion and returns its ref.
    async fn retain(
        &self,
        namespace: &str,
        snapshot_seq: u64,
        scope: &ResolvedScope,
        basis: Json,
        coverage: &Coverage,
        items: &[(String, Vec<(String, u64)>)],
    ) -> Result<String, KipError> {
        let id = format!("basis-{}", hex_id());
        let plans = [
            ("constraints", Plan::approximate(true)),
            ("commitments", Plan::approximate(true)),
            ("dependencies", Plan::approximate(true)),
            ("failures", Plan::approximate(true)),
            ("experiences", Plan::approximate(true)),
            ("skills", Plan::approximate(true)),
            ("evidence", Plan::approximate(true)),
        ];
        self.retain_as(
            &id,
            namespace,
            snapshot_seq,
            scope,
            basis,
            coverage,
            items,
            &plans,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn retain_as(
        &self,
        id: &str,
        namespace: &str,
        snapshot_seq: u64,
        scope: &ResolvedScope,
        basis: Json,
        coverage: &Coverage,
        items: &[(String, Vec<(String, u64)>)],
        plans: &[(&'static str, Plan)],
        entity: Option<&str>,
    ) -> Result<String, KipError> {
        let authorization_view = basis["authorization_view"]
            .as_str()
            .unwrap_or("kip:system")
            .to_string();
        let mut channel_states = Map::new();
        let mut plan_values = Map::new();
        for (name, plan) in plans {
            let state = coverage
                .channels
                .iter()
                .find(|(channel, _)| channel == name)
                .map(|(_, state)| state)
                .unwrap_or(ChannelState::Incomplete);
            channel_states.insert(
                (*name).into(),
                json!({"completed": state != ChannelState::Incomplete, "truncated": plan.truncation.is_some()}),
            );
            let mut selector = json!({"channel": name, "exact": plan.exact});
            if *name == "evidence"
                && let Some(target) = entity
            {
                selector["entity"] = json!(target);
                selector["claim_limit"] = json!(CHANNEL_LIMIT);
                selector["source_limit"] = json!(SEARCH_LIMIT);
            }
            let selector = anda_cognitive_nexus::content_digest(&selector)?;
            plan_values.insert(
                (*name).into(),
                json!({
                    "selector": {"artifact_ref": format!("anda-brain:recall-plan/{name}"), "content_digest": selector},
                    "scope": scope.memory_scope(),
                    "method": if plan.exact { "exact" } else { "approximate" },
                    "snapshot_seq": snapshot_seq,
                    "index_seq": snapshot_seq,
                    "covered_through_seq": snapshot_seq,
                    "authorization_view": authorization_view,
                    "complete": plan.complete,
                    "truncation_reason": plan.truncation,
                }),
            );
        }
        let recall_coverage = json!({
            "basis": basis,
            "channels": channel_states,
            "unverified_preconditions": coverage.unverified_preconditions,
            "action_eligible": coverage.action_eligible,
            "plans": plan_values,
        });
        let retained = RetainedRecall {
            namespace: namespace.to_string(),
            snapshot_seq,
            scope: scope.clone(),
            basis,
            coverage: recall_coverage,
            items: items.to_vec(),
            created_at: anda_engine::unix_ms(),
        };
        self.memory_interface
            .journal
            .put(&format!("recalls/{id}"), &retained, PutMode::Create)
            .await
            .map_err(kip_error)?;
        Ok(id.to_string())
    }

    /// `detail: "evidence"` or a plain expansion of a retained result: the
    /// retained basis and coverage, and each pinned element at the version
    /// that produced the item — never a newer one (MI §6).
    async fn expand(
        &self,
        namespace: &str,
        target: &str,
        evidence: bool,
    ) -> Result<Briefing, KipError> {
        let (basis_id, item) = match target.split_once(':') {
            Some((basis, index)) => (basis, Some(index)),
            None => (target, None),
        };
        let not_found = || KipError::not_found_or_not_visible("result reference not found");
        if !basis_id.starts_with("basis-")
            || basis_id.len() != 46
            || !basis_id[6..].bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(not_found());
        }
        let retained = self
            .memory_interface
            .journal
            .read::<RetainedRecall>(&format!("recalls/{basis_id}"))
            .await
            .map_err(kip_error)?
            .ok_or_else(not_found)?
            .value;
        if retained.namespace != namespace {
            return Err(not_found());
        }
        let selected: Vec<&(String, Vec<(String, u64)>)> = retained
            .items
            .iter()
            .filter(|(reference, _)| item.is_none() || reference == target)
            .collect();
        if item.is_some() && selected.is_empty() {
            return Err(not_found());
        }
        let mut elements = Vec::new();
        let mut uncertainties = Vec::new();
        for (_, pins) in &selected {
            for (id, version) in pins {
                match self.element_row(id, Some(retained.snapshot_seq)).await {
                    Some(row)
                        if row["_system"]["state"] != "purged"
                            && (*version == 0 || version_of(&row) == *version) =>
                    {
                        if elements.len() < MAX_ITEMS {
                            elements.push(row);
                        }
                    }
                    _ => uncertainties.push(format!(
                        "{id} as it was at this result is no longer available"
                    )),
                }
            }
        }
        let coverage = Coverage::new(
            retained.scope.requested.clone(),
            Channels::all(ChannelState::Complete),
            vec![],
            vec![],
        );
        Ok(Briefing {
            summary: format!(
                "Expansion of {target} at snapshot {}: {} element(s) retained.",
                retained.snapshot_seq,
                elements.len()
            ),
            items: vec![],
            uncertainties,
            basis_ref: basis_id.to_string(),
            coverage: Coverage {
                // An expansion reads a retained result; it never becomes a
                // current, action-eligible briefing.
                action_eligible: false,
                ..coverage
            },
            after: vec![],
            continuation_ref: None,
            details: evidence.then(|| Details {
                basis: retained.basis.clone(),
                coverage: retained.coverage.clone(),
                elements,
            }),
            attention: None,
            attention_cursor: None,
        })
    }

    /// Records `retrieved` for the returned items (Spec §66.8). The log is
    /// not cognition: it advances no sequence and reinforces nothing.
    async fn record_exposure(
        &self,
        briefing: &Briefing,
        candidates: &[Candidate],
        snapshot_seq: u64,
    ) {
        let mut entries = Vec::new();
        for candidate in candidates.iter().take(briefing.items.len()) {
            for (id, _) in &candidate.pins {
                if entries.len() >= 256 {
                    break;
                }
                entries.push(anda_cognitive_nexus::exposure::ExposureInput {
                    element_id: id.clone(),
                    exposure: anda_kip::cognitive::Exposure::Retrieved,
                    snapshot_seq,
                    decision_ref: None,
                    recall_ref: Some(briefing.basis_ref.clone()),
                });
            }
        }
        if entries.is_empty() {
            return;
        }
        if let Err(error) = self
            .memory
            .nexus()
            .system_session()
            .record_exposures(DEFAULT_SPACE, entries)
            .await
        {
            log::warn!(target: "brain", space_id = self.id(); "exposure log write failed: {error}");
        }
    }

    fn briefing_response(
        &self,
        request: &Request,
        briefing: Briefing,
        max_tokens: u64,
        warnings: Vec<String>,
    ) -> Result<Response, KipError> {
        let tokens = count_tokens(&briefing)?;
        if tokens > max_tokens as usize {
            return Err(KipError::result_limit_exceeded(format!(
                "the result needs {tokens} tokens; the budget is {max_tokens}"
            )));
        }
        let status = if briefing.coverage.complete {
            Status::Succeeded
        } else if !briefing.coverage.pending_receipts.is_empty() {
            Status::Pending
        } else {
            Status::Partial
        };
        Ok(Response {
            kip_memory: wire::KIP_MEMORY_VERSION.into(),
            request_id: request.request_id.clone(),
            operation: request.operation,
            status,
            receipt: None,
            progress: None,
            result: Some(json!(briefing)),
            error: None,
            warnings,
        })
    }
}

/// A Concept as a briefing item, by what kind of memory it is.
/// `include_resume_views` admits consolidated `WorkingState` and `SelfModel`
/// items on `mode: "resume"` without turning derived views that a `RecallAgent`
/// merely inspected for staleness into `accepted` claims on `answer`/`action` passes.
fn concept_item(
    row: &Json,
    required: bool,
    include_resume_views: bool,
    learning_standing: bool,
) -> Option<Candidate> {
    let id = row["id"].as_str()?;
    let type_name = row["schema_ref"].as_str().map(local).unwrap_or("");
    let attributes = &row["attributes"];
    let name = row["name"].as_str().unwrap_or("");
    let summary = attributes["summary"]
        .as_str()
        .or_else(|| attributes["goal"].as_str())
        .unwrap_or(name);
    // The host's own scope handles are bookkeeping, not memory.
    if attributes["event_class"] == "memory_scope" {
        return None;
    }
    let (role, status, standing, text, required) = match type_name {
        "Insight" if attributes["insight_class"] == "constraint" => (
            ItemRole::Constraint,
            EpistemicStatus::Accepted,
            None,
            format!("Constraint: {summary}"),
            true,
        ),
        "Commitment" => {
            let status = attributes["status"].as_str().unwrap_or("pending");
            if !matches!(status, "pending" | "blocked") {
                return None;
            }
            (
                ItemRole::Constraint,
                EpistemicStatus::Accepted,
                None,
                format!(
                    "Open commitment ({status}): {summary}{}",
                    attributes["due_at"]
                        .as_str()
                        .map(|due| format!(", due {due}"))
                        .unwrap_or_default()
                ),
                required,
            )
        }
        "Experience" | "Event" => {
            let outcome = attributes["outcome_status"].as_str().unwrap_or("unknown");
            let failed = matches!(outcome, "failure" | "aborted");
            (
                if failed {
                    ItemRole::Warning
                } else {
                    ItemRole::Experience
                },
                if failed {
                    EpistemicStatus::Uncertain
                } else {
                    EpistemicStatus::NotApplicable
                },
                None,
                format!(
                    "{} ({outcome}): {summary}",
                    if failed { "Past failure" } else { "Experience" }
                ),
                required || failed,
            )
        }
        "WorkingState" if include_resume_views => {
            if summary.trim().is_empty() {
                return None;
            }
            (
                ItemRole::Fact,
                EpistemicStatus::Accepted,
                None,
                format!("Working state: {summary}"),
                required,
            )
        }
        "SelfModel" if include_resume_views => {
            if summary.trim().is_empty() {
                return None;
            }
            (
                ItemRole::Fact,
                EpistemicStatus::Accepted,
                None,
                format!("Self model: {summary}"),
                required,
            )
        }
        "Skill" => {
            let revoked = row["_system"]["lifecycle"]["status"] == "revoked"
                || attributes["status"] == "revoked";
            let detail = if !summary.trim().is_empty() && summary != name {
                format!("{name} — {summary}")
            } else {
                name.to_string()
            };
            let (skill_standing, label) = if revoked {
                (
                    Standing::Revoked,
                    format!("Procedure (revoked, grants no permission): {detail}"),
                )
            } else if learning_standing && attributes["status"] == "adopted" {
                let cur_rev = row["structural"].as_object().and_then(|st| {
                    st.iter()
                        .find(|(k, _)| local(k) == "current_revision")
                        .and_then(|(_, v)| v.as_array()?.first())
                        .and_then(reference_id)
                });
                let cur_eval = row["structural"].as_object().and_then(|st| {
                    st.iter()
                        .find(|(k, _)| local(k) == "current_evaluation")
                        .and_then(|(_, v)| v.as_array()?.first())
                        .and_then(reference_id)
                });
                let grading = row["facets"].as_object().and_then(|facets| {
                    facets
                        .iter()
                        .find(|(k, _)| local(k) == "GradingState")
                        .map(|(_, v)| v)
                });
                let verified = match (cur_rev, cur_eval, grading) {
                    (Some(rev), Some(ev), Some(g)) => {
                        g["revision_ref"].as_str() == Some(rev)
                            && g["evaluation_ref"].as_str() == Some(ev)
                    }
                    _ => false,
                };
                if verified {
                    (
                        Standing::Validated,
                        format!("Procedure (validated, grants no permission): {detail}"),
                    )
                } else {
                    (
                        Standing::Unverifiable,
                        format!("Procedure (unverifiable, grants no permission): {detail}"),
                    )
                }
            } else {
                (
                    Standing::Unproven,
                    format!("Procedure candidate (unproven, grants no permission): {detail}"),
                )
            };
            (
                ItemRole::Procedure,
                EpistemicStatus::NotApplicable,
                Some(skill_standing),
                label,
                required,
            )
        }
        "Insight" => (
            ItemRole::Fact,
            EpistemicStatus::Accepted,
            None,
            format!("Insight: {summary}"),
            required,
        ),
        _ => return None,
    };
    let evidence_refs: Vec<String> = if type_name == "Insight" {
        row["governance"]["authority_lineage"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Json::as_str)
            .filter(|r| r.starts_with("E-"))
            .take(32)
            .map(str::to_string)
            .collect()
    } else {
        vec![]
    };
    Some(Candidate {
        item: MemoryItem {
            reference: String::new(),
            text: truncate(&text, 4096),
            role,
            epistemic_status: status,
            evidence_refs,
            action_eligible: false,
            standing,
        },
        pins: vec![(id.to_string(), version_of(row))],
        required,
    })
}

fn role_rank(role: ItemRole) -> u8 {
    match role {
        ItemRole::Constraint => 0,
        ItemRole::Warning => 1,
        ItemRole::Fact => 2,
        ItemRole::Procedure => 3,
        ItemRole::Experience => 4,
        ItemRole::Source => 5,
    }
}

fn resume_priority_rank(c: &Candidate) -> u8 {
    let text = c.item.text.as_str();
    match c.item.role {
        ItemRole::Constraint if text.starts_with("Constraint:") => 0,
        ItemRole::Constraint => 1,
        ItemRole::Warning => 2,
        ItemRole::Fact if text.starts_with("Working state:") => 3,
        ItemRole::Procedure if c.item.standing != Some(Standing::Revoked) => 4,
        ItemRole::Fact if text.contains(" · ") => 5,
        ItemRole::Fact if text.starts_with("Self model:") => 6,
        ItemRole::Fact => 7,
        ItemRole::Procedure => 8,
        ItemRole::Experience => 9,
        ItemRole::Source => 10,
    }
}

/// Orders budget-admitted resume items in balanced tiers so no verbose category
/// starves WorkingState, Constraints, open Commitments, Skills, or core BELIEF facts.
fn balance_resume_candidates(candidates: &mut Vec<Candidate>) {
    let mut ws = Vec::new();
    let mut constraints = Vec::new();
    let mut commitments = Vec::new();
    let mut warnings = Vec::new();
    let mut skills = Vec::new();
    let mut beliefs = Vec::new();
    let mut self_models = Vec::new();
    let mut insights = Vec::new();
    let mut rest = Vec::new();

    for c in std::mem::take(candidates) {
        let t = c.item.text.as_str();
        match c.item.role {
            ItemRole::Fact if t.starts_with("Working state:") => ws.push(c),
            ItemRole::Constraint if t.starts_with("Constraint:") => constraints.push(c),
            ItemRole::Constraint => commitments.push(c),
            ItemRole::Warning => warnings.push(c),
            ItemRole::Procedure if c.item.standing != Some(Standing::Revoked) => skills.push(c),
            ItemRole::Fact if t.contains(" · ") => beliefs.push(c),
            ItemRole::Fact if t.starts_with("Self model:") => self_models.push(c),
            ItemRole::Fact => insights.push(c),
            _ => rest.push(c),
        }
    }

    fn take_up_to<T>(src: &mut Vec<T>, n: usize, dst: &mut Vec<T>) {
        let k = src.len().min(n);
        dst.extend(src.drain(..k));
    }

    take_up_to(&mut ws, 1, candidates);
    take_up_to(&mut constraints, 3, candidates);
    take_up_to(&mut commitments, 3, candidates);
    take_up_to(&mut warnings, 2, candidates);
    take_up_to(&mut skills, 2, candidates);
    take_up_to(&mut beliefs, 4, candidates);
    take_up_to(&mut self_models, 1, candidates);
    take_up_to(&mut insights, 3, candidates);

    candidates.extend(constraints);
    candidates.extend(commitments);
    candidates.extend(warnings);
    candidates.extend(skills);
    candidates.extend(beliefs);
    candidates.extend(ws);
    candidates.extend(self_models);
    candidates.extend(insights);
    candidates.extend(rest);
}

fn channels_of(plans: &[(&'static str, Plan)]) -> Channels {
    let state = |name: &str| {
        plans
            .iter()
            .find(|(channel, _)| *channel == name)
            .map(|(_, plan)| plan.state())
            .unwrap_or(ChannelState::Incomplete)
    };
    Channels {
        constraints: state("constraints"),
        commitments: state("commitments"),
        dependencies: state("dependencies"),
        failures: state("failures"),
        experiences: state("experiences"),
        skills: state("skills"),
        evidence: state("evidence"),
    }
}

fn count_tokens(briefing: &Briefing) -> Result<usize, KipError> {
    let text =
        serde_json::to_string(briefing).map_err(|e| KipError::internal_error(e.to_string()))?;
    crate::recall_budget::count(&text).map_err(|e| KipError::internal_error(e.to_string()))
}

fn dedup(mut values: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    values.retain(|v| seen.insert(v.clone()));
    values.truncate(128);
    values
}

/// `AS OF SEQ` makes every read of the pass rebuild its rows from the version
/// log, so the model is asked for it only when the caller fixed a sequence.
#[cfg(test)]
#[test]
fn the_prompt_names_a_sequence_only_when_the_caller_fixed_one() {
    let prompt = |as_of| {
        recall_prompt(
            "What does Ada prefer?",
            RecallMode::Answer,
            &ResolvedScope::default(),
            None,
            as_of,
            &RecallInput::default(),
        )
    };
    assert!(!prompt(None).contains("AS OF SEQ"));
    assert!(prompt(Some(7)).contains("`AS OF SEQ 7`"));
}

#[cfg(test)]
#[tokio::test]
async fn live_search_only_populates_the_matching_snapshot() {
    let app =
        crate::testkit::app_state_core("search_snapshot", Default::default(), vec![], "test", 0);
    let space = crate::testkit::create_loaded_space(&app, "search_snapshot").await;
    let before = space.memory_seq().await.unwrap();
    let created = anda_kip::execute_request(
        space.memory.nexus().as_ref(),
        &kip::request(
            r#"MUTATE {
            CREATE CONCEPT ?a { TYPE "Experience" NAME "release trial"
                SET ATTRIBUTES {goal: "release", outcome_status: "failure"} }
            CREATE CONCEPT ?b { TYPE "Experience" NAME "release retry"
                SET ATTRIBUTES {goal: "release", outcome_status: "success"} }
        }"#,
        ),
    )
    .await;
    assert!(kip::succeeded(&created), "{created:?}");
    let scope = ResolvedScope::default();
    let cache = ReadCache::default();
    let ((failed, fp), (passed, ep)) = space
        .experience_channels(&cache, "release", &scope, Some(before))
        .await;
    assert!(!fp.complete && !ep.complete);
    assert!(failed.is_empty() && passed.is_empty() && cache.rows.lock().is_empty());

    let current = space.memory_seq().await.unwrap();
    let ((failed, fp), (passed, ep)) = space
        .experience_channels(&cache, "release", &scope, Some(current))
        .await;
    assert!(fp.complete && ep.complete);
    assert_eq!((failed.len(), passed.len()), (1, 1));
    assert!(failed[0].required);
    assert_eq!(cache.rows.lock().len(), 2);
    space.close().await.unwrap();
}

fn hex_id() -> String {
    let bytes: [u8; 20] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A read's result without what differs between two reads of unchanged memory:
/// the coordinate it was taken at, how SEARCH scored it among everything else,
/// and the strength computed for the instant of the read.
fn without_coordinates(value: &Json) -> Json {
    match value {
        Json::Array(items) => items.iter().map(without_coordinates).collect(),
        Json::Object(fields) => fields
            .iter()
            .filter(|(key, value)| match key.as_str() {
                "basis" => value.get("snapshot_seq").is_none(),
                "search_context" => value.get("index_seq").is_none(),
                "retrieval" => value.get("score").is_none(),
                "score" => !fields.contains_key("retrieval"),
                "effective_strength" => false,
                _ => true,
            })
            .map(|(key, value)| (key.clone(), without_coordinates(value)))
            .collect(),
        other => other.clone(),
    }
}

/// The Recall pass's question, with the request's scope, times and
/// transient context stated as data.
fn recall_prompt(
    query: &str,
    mode: RecallMode,
    scope: &ResolvedScope,
    valid_at: Option<&str>,
    as_of: Option<u64>,
    input: &RecallInput,
) -> String {
    let mut lines = vec![query.to_string(), String::new()];
    lines.push(format!(
        "[Memory Interface recall — mode {mode:?}. Read-only: write nothing.]"
    ));
    if !scope.contexts.is_empty() {
        lines.push(format!(
            "Scope: only memory whose context_refs are within {:?} (task {}) applies; memory \
             from other tasks does not.",
            scope.contexts,
            scope.task.as_deref().unwrap_or("none")
        ));
    }
    if let Some(at) = valid_at {
        lines.push(format!("Answer for world time {at} (`FOR TIME`)."));
    }
    if let Some(seq) = as_of {
        lines.push(format!("Answer as the Brain stood at `AS OF SEQ {seq}`."));
    }
    if let Some(goal) = &input.goal {
        lines.push(format!("Goal: {goal}"));
    }
    if let Some(context) = &input.context {
        lines.push(format!(
            "Current situation (transient, not memory; do not store): {context}"
        ));
    }
    lines.join("\n")
}
