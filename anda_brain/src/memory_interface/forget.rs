//! forget (MI §4): a bounded, governed ErasurePlan (Spec §60.7) over an
//! exact target, and a report of what was actually erased.
//!
//! `payload_only` purges an Evidence payload (or a staged source's bytes and
//! the Evidence captured from it) and keeps the element. `semantic` erases the
//! memory and what was formed from it: a claim goes through the product
//! deletion path — its tuple, every Assertion on it, their Evidence and their
//! dependents, with the sources suppressed so Formation never re-ingests
//! them — and the host then scrubs its own copies: staged source bytes, the
//! Formation transcripts of those sources, every other Formation, Maintenance
//! and Recall transcript that named an erased element, usage-ledger rows and
//! the probe miss cache. `completed` is reported only after the Nexus
//! validated the plan's element and payload surfaces and the host verified its
//! own; a legal hold is `blocked`; a target whose sources cannot be enumerated,
//! or a host copy that could not be cleared yet, is `partial`. Sending a
//! partial forget again under its key clears the copies that were left, since
//! the erased element can no longer be named as a target. A semantic forget is
//! the owner's decision (MI §4, single-agent preset): a delegated Space token
//! cannot ask for one.
use super::*;
use crate::product::{ChangeInput, ChangeKind};
use anda_kip::memory::binding::{ForgetInput, ForgetMode, ForgetResult, ForgetStatus};
use object_store::PutMode;
use std::collections::BTreeSet;

/// The ErasurePlan and its coverage, retained with the receipt.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetainedPlan {
    pub plan_ref: String,
    pub namespace: String,
    pub receipt_ref: String,
    /// The ErasurePlan (`kip-cognitive-records.schema.json#/$defs/ErasurePlan`).
    pub plan: Json,
    /// Host surfaces outside the Nexus: `(surface, ref, state)`.
    pub host_surfaces: Vec<(String, String, String)>,
    /// Whether every target and source was enumerated and erased. Only then
    /// can clearing the host's own copies complete the plan.
    #[serde(default)]
    pub sources_verified: bool,
}

/// How many stored records a forget reads at once while it looks for copies.
const FORGET_SCAN_READS: usize = 8;

/// Whether a forget erased what it could but not everything it names.
fn is_partial(record: &intake::IntakeRecord) -> bool {
    record
        .result
        .as_ref()
        .is_some_and(|result| result["status"] == "partial")
}

/// The status and summary of an erasure, before its plan and host copies are
/// checked. `unverified` says why the erasure itself is incomplete.
fn erase_outcome(
    unverified: Option<String>,
    targets: usize,
    surfaces: usize,
) -> (ForgetStatus, String) {
    match unverified {
        Some(reason) => (ForgetStatus::Partial, reason),
        None => (
            ForgetStatus::Completed,
            format!(
                "Erased {targets} element(s) or payload(s) and {surfaces} host copy surface(s)."
            ),
        ),
    }
}

fn target(reference: &str, surface: &str, state: &str) -> Json {
    json!({"ref": reference, "surface": surface, "state": state})
}

#[derive(Default)]
struct SourceTargets {
    evidence: BTreeSet<String>,
    owned_concepts: BTreeSet<String>,
    conversations: BTreeSet<String>,
    incomplete: bool,
}

impl Space {
    /// forget (see the module docs).
    pub(crate) async fn memory_forget(
        self: &Arc<Self>,
        namespace: &str,
        owner: bool,
        request: &Request,
        input: ForgetInput,
    ) -> Result<Response, KipError> {
        if input.mode == ForgetMode::Semantic && !owner {
            return Err(KipError::not_authorized(
                "a semantic forget is the owner's decision; use an owner credential",
            ));
        }
        let key = request
            .idempotency_key
            .as_deref()
            .ok_or_else(|| KipError::invalid_request_envelope("forget needs a key"))?;
        let meaning = anda_cognitive_nexus::content_digest(&json!({
            "operation": request.operation,
            "input": request.input,
        }))?;
        let receipt_ref = format!(
            "rcpt-{}",
            intake::key_id(namespace, self.id(), request.operation, key)?
        );
        let journal = &self.memory_interface.journal;
        let record_path = intake::receipt_path(&receipt_ref)?;
        let _gate = self.memory_interface.gate.lock().await;
        if let Some(existing) = journal
            .read::<intake::IntakeRecord>(&record_path)
            .await
            .map_err(kip_error)?
        {
            let existing = existing.value;
            if existing.namespace != namespace || existing.intent_digest != meaning {
                return Err(KipError::new(
                    KipErrorCode::IdempotencyConflict,
                    "this idempotency key was used for a different request",
                ));
            }
            drop(_gate);
            let existing = if is_partial(&existing) {
                self.retry_forget(receipt_ref).await?
            } else {
                existing
            };
            return self.forget_response(request, existing).await;
        }
        let record = intake::IntakeRecord {
            receipt: wire::Receipt {
                receipt_ref: receipt_ref.clone(),
                operation: Operation::Forget,
                space_id: self.id().to_string(),
                accepted_seq: self.memory_seq().await?,
            },
            namespace: namespace.to_string(),
            intent_digest: meaning,
            scope: ResolvedScope::default(),
            source_ref: None,
            source_digest: None,
            conversation: None,
            intent: None,
            terminal: None,
            result: None,
            warnings: vec![],
            created_at: anda_engine::unix_ms(),
        };
        journal
            .create(&record_path, &record)
            .await
            .map_err(kip_error)?;
        drop(_gate);
        // The erasure runs as durable host work: a dropped request never
        // leaves a purge half-applied, and the receipt reports what it did.
        let this = self.clone();
        let namespace = namespace.to_string();
        let run = self
            .memory_interface
            .tasks
            .run(async move {
                let outcome = this.erase(&namespace, &receipt_ref, &input).await;
                this.settle_forget(&receipt_ref, outcome)
                    .await
                    .map_err(Into::into)
            })
            .await
            .map_err(kip_error)?;
        self.forget_response(request, run).await
    }

    async fn forget_response(
        self: &Arc<Self>,
        request: &Request,
        record: intake::IntakeRecord,
    ) -> Result<Response, KipError> {
        let progress = self.progress_of(&record).await?;
        let result = record.result.clone().unwrap_or_else(|| {
            json!(ForgetResult {
                status: ForgetStatus::Pending,
                plan_ref: plan_ref(&record.receipt.receipt_ref),
                summary: "Erasure is in progress.".into(),
                coverage_ref: plan_ref(&record.receipt.receipt_ref),
            })
        });
        let partial = is_partial(&record);
        let response = mutation_response(
            request,
            record.receipt.clone(),
            progress,
            result,
            record.warnings.clone(),
        );
        Ok(if partial && response.status == Status::Pending {
            with_status(response, Status::Partial)
        } else {
            response
        })
    }

    /// The ErasurePlan behind a forget, for its owner.
    pub async fn memory_plan(&self, namespace: &str, plan: &str) -> Result<Json, KipError> {
        let id = plan
            .strip_prefix("plan-")
            .ok_or_else(|| KipError::not_found_or_not_visible("plan not found"))?;
        let retained = self
            .memory_interface
            .journal
            .read::<RetainedPlan>(&format!("plans/{id}"))
            .await
            .map_err(kip_error)?
            .ok_or_else(|| KipError::not_found_or_not_visible("plan not found"))?
            .value;
        if retained.namespace != namespace {
            return Err(KipError::not_found_or_not_visible("plan not found"));
        }
        Ok(json!({
            "plan_ref": retained.plan_ref,
            "receipt_ref": retained.receipt_ref,
            "plan": retained.plan,
            "host_surfaces": retained.host_surfaces.iter().map(|(surface, reference, state)| {
                json!({"surface": surface, "ref": reference, "state": state})
            }).collect::<Vec<_>>(),
        }))
    }

    async fn settle_forget(
        &self,
        receipt_ref: &str,
        outcome: Result<(ForgetStatus, String, u64), KipError>,
    ) -> Result<intake::IntakeRecord, KipError> {
        let journal = &self.memory_interface.journal;
        let path = intake::receipt_path(receipt_ref)?;
        let mut last = None;
        for _ in 0..JOURNAL_UPDATE_ATTEMPTS {
            let stored = journal
                .read::<intake::IntakeRecord>(&path)
                .await
                .map_err(kip_error)?
                .ok_or_else(|| KipError::internal_error("receipt vanished"))?;
            let mut record = stored.value;
            match &outcome {
                Ok((status, summary, seq)) => {
                    record.result = Some(json!(ForgetResult {
                        status: *status,
                        plan_ref: plan_ref(receipt_ref),
                        summary: summary.clone(),
                        coverage_ref: plan_ref(receipt_ref),
                    }));
                    record.terminal = match status {
                        ForgetStatus::Completed => Some(wire::Progress {
                            receipt_ref: receipt_ref.to_string(),
                            phase: wire::Phase::Available,
                            disposition: Some(wire::Disposition::Erased),
                            resolved_seq: Some(*seq),
                            available_seq: Some(*seq),
                            reason: None,
                            error: None,
                        }),
                        ForgetStatus::Blocked => Some(wire::Progress {
                            receipt_ref: receipt_ref.to_string(),
                            phase: wire::Phase::Failed,
                            disposition: None,
                            resolved_seq: None,
                            available_seq: None,
                            reason: Some(summary.clone()),
                            error: Some(error_object(&KipError::new(
                                KipErrorCode::LegalHoldConflict,
                                summary.clone(),
                            ))),
                        }),
                        _ => None,
                    };
                    // A retry replaces what the attempt before it reported.
                    record
                        .warnings
                        .retain(|note| !note.starts_with("partial: "));
                    if *status == ForgetStatus::Partial {
                        record.warnings.push(format!("partial: {summary}"));
                    }
                }
                Err(error) => {
                    record.terminal = Some(wire::Progress {
                        receipt_ref: receipt_ref.to_string(),
                        phase: wire::Phase::Failed,
                        disposition: None,
                        resolved_seq: None,
                        available_seq: None,
                        reason: Some("the erasure could not run".into()),
                        error: Some(error_object(error)),
                    });
                }
            }
            match journal
                .put(&path, &record, PutMode::Update(stored.version))
                .await
            {
                Ok(()) => return Ok(record),
                Err(error) => last = Some(error),
            }
        }
        Err(journal_update_failed(last))
    }

    /// Clears the host copies a partial forget had to leave, and completes it
    /// once nothing else stands in the way. A failed retry changes nothing: the
    /// receipt stays partial and can be sent again.
    async fn retry_forget(
        self: &Arc<Self>,
        receipt_ref: String,
    ) -> Result<intake::IntakeRecord, KipError> {
        let this = self.clone();
        self.memory_interface
            .tasks
            .run(async move {
                let memory = &this.memory_interface;
                let _retry = memory.forget_retry.lock().await;
                let record = memory
                    .journal
                    .read::<intake::IntakeRecord>(&intake::receipt_path(&receipt_ref)?)
                    .await?
                    .ok_or("receipt vanished")?
                    .value;
                if !is_partial(&record) {
                    return Ok(record);
                }
                let outcome = this.erase_left_copies(&record).await?;
                this.settle_forget(&receipt_ref, Ok(outcome))
                    .await
                    .map_err(Into::into)
            })
            .await
            .map_err(kip_error)
    }

    async fn erase_left_copies(
        &self,
        record: &intake::IntakeRecord,
    ) -> Result<(ForgetStatus, String, u64), KipError> {
        let receipt_ref = record.receipt.receipt_ref.as_str();
        let retained = self
            .memory_interface
            .journal
            .read::<RetainedPlan>(&format!("plans/{}", &receipt_ref[5..]))
            .await
            .map_err(kip_error)?
            .ok_or_else(|| KipError::internal_error("erasure plan vanished"))?
            .value;
        let targets = retained.plan["targets"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let erased_ids: BTreeSet<String> = targets
            .iter()
            .filter(|target| target["surface"] == "element" && target["state"] == "erased")
            .filter_map(|target| target["ref"].as_str().map(str::to_string))
            .collect();

        let mut host_surfaces = Vec::new();
        for (surface, reference, mut state) in retained.host_surfaces {
            match surface.as_str() {
                // Recounted below, over everything stored by now.
                "summary" | "cache" => continue,
                "replay" if state != "erased" => {
                    if let Some(id) = reference
                        .strip_prefix("formation:")
                        .and_then(|id| id.parse().ok())
                        && self.scrub_formation_conversation(id).await?
                    {
                        state = "erased".into();
                    }
                }
                _ => {}
            }
            host_surfaces.push((surface, reference, state));
        }
        host_surfaces.extend(self.scrub_element_copies(&erased_ids).await?);

        let unverified = (!retained.sources_verified).then(|| {
            record
                .result
                .as_ref()
                .and_then(|result| result["summary"].as_str())
                .unwrap_or_default()
                .to_string()
        });
        let (status, summary) = erase_outcome(unverified, targets.len(), host_surfaces.len());
        self.finish_plan(
            &retained.namespace,
            receipt_ref,
            retained.plan["scope"].as_str().unwrap_or_default(),
            targets,
            host_surfaces,
            serde_json::from_value(retained.plan["source_event_refs"].clone()).unwrap_or_default(),
            status,
            summary,
        )
        .await
    }

    /// Runs the plan and returns its status, a summary and the sequence the
    /// last erasure committed at.
    async fn erase(
        self: &Arc<Self>,
        namespace: &str,
        receipt_ref: &str,
        input: &ForgetInput,
    ) -> Result<(ForgetStatus, String, u64), KipError> {
        let nexus = self.memory.nexus();
        let mut nexus_targets: Vec<Json> = Vec::new();
        let mut host_surfaces: Vec<(String, String, String)> = Vec::new();
        let mut source_roots: Vec<String> = Vec::new();
        let mut erased_ids: BTreeSet<String> = BTreeSet::new();
        let mut suppressed: BTreeSet<String> = BTreeSet::new();
        let mut partial: Option<String> = None;
        let target_ref = input.target_ref.as_str();

        // The staged source a target names, and the Evidence captured from it.
        let mut evidence_targets: Vec<String> = Vec::new();
        let mut staged: Option<String> = None;
        let mut owned_concepts = BTreeSet::new();
        if target_ref.starts_with("src-") {
            let source = self.staged_memory_source(namespace, target_ref).await?;
            staged = Some(source.source_ref.clone());
            suppressed.insert(format!("memory-source:{}", source.source_ref));
            suppressed.insert(format!("memory-source-digest:{}", source.source_digest));
            let targets = self.targets_of_source(&source.source_ref).await?;
            evidence_targets.extend(targets.evidence);
            if input.mode == ForgetMode::Semantic {
                owned_concepts = targets.owned_concepts;
                suppressed.extend(targets.conversations);
                if targets.incomplete {
                    partial = Some("some source outputs have no complete ownership trace or are still processing".into());
                }
            }
        } else {
            let id: ElementId = target_ref
                .parse()
                .map_err(|_| KipError::not_found_or_not_visible("forget target not found"))?;
            match nexus.store.get_element(id).await {
                Ok(element) if element.space() == DEFAULT_SPACE && element.state() != "purged" => {}
                _ => {
                    return Err(KipError::not_found_or_not_visible(
                        "forget target not found",
                    ));
                }
            }
            if id.kind == anda_kip::ElementKind::Evidence {
                evidence_targets.push(id.to_string());
            }
        }

        match input.mode {
            ForgetMode::PayloadOnly => {
                if evidence_targets.is_empty() && staged.is_none() {
                    return Err(KipError::constraint_violation(
                        "payload_only forgets an Evidence payload or a staged source",
                    ));
                }
                for evidence in &evidence_targets {
                    let response = self
                        .run_kip_settlement(crate::kip::request_with(
                            "PURGE PAYLOAD :id CONFIRM \"PURGE\"",
                            crate::kip::param("id", evidence.as_str()),
                        ))
                        .await
                        .map_err(kip_error)?;
                    if !crate::kip::succeeded(&response) {
                        let error = crate::kip::error_message(&response);
                        if error.contains("LegalHold") || error.contains("legal hold") {
                            return self
                                .finish_plan(
                                    namespace,
                                    receipt_ref,
                                    "payload_only",
                                    nexus_targets,
                                    host_surfaces,
                                    source_roots,
                                    ForgetStatus::Blocked,
                                    format!("a legal hold retains {evidence}"),
                                )
                                .await;
                        }
                        return Err(KipError::internal_error(error));
                    }
                    nexus_targets.push(target(evidence, "payload", "erased"));
                }
            }
            ForgetMode::Semantic => {
                // A claim goes through product deletion; so does any Evidence
                // a claim cites. Evidence nothing cites is purged directly.
                let mut claims: Vec<String> = Vec::new();
                if target_ref.starts_with("A-") {
                    claims.push(target_ref.to_string());
                } else if target_ref.starts_with("P-") {
                    claims.extend(self.assertions_on(target_ref).await?);
                }
                for evidence in &evidence_targets {
                    claims.extend(self.assertions_citing(evidence).await?);
                }
                claims.sort();
                claims.dedup();
                let (sources, extra_dependents, candidate_choices) = self
                    .semantic_closure_before_delete(&claims, &evidence_targets)
                    .await?;
                owned_concepts.extend(extra_dependents);

                // Refuse early with zero writes if any element in the semantic
                // closure, the Evidence behind the claims included, carries an
                // active legal hold.
                for id in claims
                    .iter()
                    .chain(sources.iter())
                    .chain(owned_concepts.iter())
                {
                    if self.held(id).await {
                        return self
                            .finish_plan(
                                namespace,
                                receipt_ref,
                                "semantic_forgetting",
                                nexus_targets,
                                host_surfaces,
                                source_roots,
                                ForgetStatus::Blocked,
                                format!("a legal hold retains {id} or its closure"),
                            )
                            .await;
                    }
                }

                // Purge owned narrative/work Concept dependents before
                // `product_delete` so direct `Concept -> Evidence` edges do
                // not trigger `product_prepare`'s conservative Concept guard.
                let pre_purge_concepts: Vec<String> = owned_concepts
                    .iter()
                    .filter(|id| id.starts_with("C-"))
                    .cloned()
                    .collect();
                for id in pre_purge_concepts {
                    let parsed: ElementId = id.parse()?;
                    if nexus.store.get_element(parsed).await?.state() == "purged" {
                        continue;
                    }
                    // Never pre-purge a Concept referenced by an active Proposition
                    // before `product_delete`, or `authorized_cascade` would erase
                    // the Proposition before `product_delete` reads it.
                    let mut has_active_prop = false;
                    for r in nexus.store.referrers(DEFAULT_SPACE, parsed).await? {
                        if r.kind == anda_kip::ElementKind::Proposition
                            && nexus
                                .store
                                .get_element(r)
                                .await
                                .is_ok_and(|el| el.state() != "purged")
                        {
                            has_active_prop = true;
                            break;
                        }
                    }
                    if has_active_prop {
                        continue;
                    }
                    let response = self
                        .run_kip_settlement(crate::kip::request_with(
                            "PURGE :id REFERENCE POLICY \"authorized_cascade\" CONFIRM \"PURGE\"",
                            crate::kip::param("id", id.as_str()),
                        ))
                        .await
                        .map_err(kip_error)?;
                    if !crate::kip::succeeded(&response) {
                        let error = crate::kip::error_message(&response);
                        if error.contains("LegalHold") || error.contains("legal hold") {
                            return self
                                .finish_plan(
                                    namespace,
                                    receipt_ref,
                                    "semantic_forgetting",
                                    nexus_targets,
                                    host_surfaces,
                                    source_roots,
                                    ForgetStatus::Blocked,
                                    format!("a legal hold retains {id}"),
                                )
                                .await;
                        }
                        return Err(KipError::internal_error(error));
                    }
                    for change in crate::kip::ok_result(&response)
                        .and_then(|r| r.get("changes"))
                        .and_then(Json::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|change| change["op"] == "purge")
                    {
                        if let Some(purged) = change["id"].as_str() {
                            nexus_targets.push(target(purged, "element", "erased"));
                            erased_ids.insert(purged.to_string());
                        }
                    }
                }

                for claim in &claims {
                    if erased_ids.contains(claim) {
                        continue;
                    }
                    match self.product_delete(receipt_ref, claim).await {
                        Ok((targets, sources)) => {
                            for (id, kind) in targets {
                                if kind == "evidence" {
                                    source_roots.push(id.clone());
                                }
                                nexus_targets.push(target(&id, "element", "erased"));
                                erased_ids.insert(id);
                            }
                            suppressed.extend(sources);
                        }
                        Err(error) if error.to_string().contains("unsupported_scope") => {
                            // A held element, or sources that cannot be
                            // verified: nothing of this claim was erased.
                            if self.held(claim).await {
                                return self
                                    .finish_plan(
                                        namespace,
                                        receipt_ref,
                                        "semantic_forgetting",
                                        nexus_targets,
                                        host_surfaces,
                                        source_roots,
                                        ForgetStatus::Blocked,
                                        format!("a legal hold retains {claim} or its closure"),
                                    )
                                    .await;
                            }
                            partial = Some(format!(
                                "{claim}'s sources cannot be verified, so it was not erased"
                            ));
                            nexus_targets.push(target(claim, "element", "pending"));
                        }
                        Err(error) => return Err(kip_error(error)),
                    }
                }
                // Purge Choice Concepts left completely unreferenced after
                // their Proposition(s) were erased so forgotten values cannot
                // survive as orphan Concept rows.
                for choice_id in candidate_choices {
                    if erased_ids.contains(&choice_id) {
                        continue;
                    }
                    let Ok(parsed) = choice_id.parse::<ElementId>() else {
                        continue;
                    };
                    if nexus
                        .store
                        .get_element(parsed)
                        .await
                        .is_ok_and(|el| el.state() == "purged")
                    {
                        continue;
                    }
                    let referrers = nexus.store.referrers(DEFAULT_SPACE, parsed).await?;
                    let mut still_referenced = false;
                    for r in referrers {
                        let rid = r.to_string();
                        if erased_ids.contains(&rid) || owned_concepts.contains(&rid) {
                            continue;
                        }
                        if nexus
                            .store
                            .get_element(r)
                            .await
                            .is_ok_and(|el| el.state() != "purged")
                        {
                            still_referenced = true;
                            break;
                        }
                    }
                    if !still_referenced {
                        owned_concepts.insert(choice_id);
                    }
                }
                // Anything the product deletion did not reach: the target
                // itself, or uncited Evidence.
                let mut direct: Vec<String> = evidence_targets
                    .iter()
                    .filter(|id| !erased_ids.contains(*id))
                    .cloned()
                    .collect();
                direct.extend(
                    owned_concepts
                        .iter()
                        .filter(|id| !erased_ids.contains(*id))
                        .cloned(),
                );
                if !target_ref.starts_with("src-")
                    && !erased_ids.contains(target_ref)
                    && !claims.iter().any(|c| c == target_ref)
                {
                    direct.push(target_ref.to_string());
                }
                for id in direct {
                    if nexus.store.get_element(id.parse()?).await?.state() == "purged" {
                        continue;
                    }
                    if let Ok(Element::Evidence(row)) = nexus.store.get_element(id.parse()?).await {
                        let source =
                            crate::product::source_from_evidence(&row).map_err(kip_error)?;
                        let mut keys = BTreeSet::new();
                        if self.add_source_keys(&source, &mut keys).await.is_ok() {
                            suppressed.extend(keys);
                        }
                        source_roots.push(id.clone());
                    }
                    let response = self
                        .run_kip_settlement(crate::kip::request_with(
                            "PURGE :id REFERENCE POLICY \"authorized_cascade\" CONFIRM \"PURGE\"",
                            crate::kip::param("id", id.as_str()),
                        ))
                        .await
                        .map_err(kip_error)?;
                    if !crate::kip::succeeded(&response) {
                        let error = crate::kip::error_message(&response);
                        if error.contains("LegalHold") || error.contains("legal hold") {
                            return self
                                .finish_plan(
                                    namespace,
                                    receipt_ref,
                                    "semantic_forgetting",
                                    nexus_targets,
                                    host_surfaces,
                                    source_roots,
                                    ForgetStatus::Blocked,
                                    format!("a legal hold retains {id}"),
                                )
                                .await;
                        }
                        return Err(KipError::internal_error(error));
                    }
                    for change in crate::kip::ok_result(&response)
                        .and_then(|r| r.get("changes"))
                        .and_then(Json::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|change| change["op"] == "purge")
                    {
                        if let Some(purged) = change["id"].as_str() {
                            nexus_targets.push(target(purged, "element", "erased"));
                            erased_ids.insert(purged.to_string());
                        }
                    }
                    if !id.starts_with("E-")
                        && !owned_concepts.contains(&id)
                        && source_roots.is_empty()
                    {
                        partial.get_or_insert_with(|| {
                            format!(
                                "{id} was purged, but the sources it was formed from were not \
                                 enumerated, so erasure of their copies is not verified"
                            )
                        });
                    }
                }
                if !suppressed.is_empty() {
                    self.suppress_sources(&suppressed).await?;
                }
            }
        }

        // Host surfaces: staged bytes, Formation and Recall transcripts,
        // ledgers and caches.
        let mut staged_refs: BTreeSet<String> = suppressed
            .iter()
            .filter_map(|key| key.strip_prefix("memory-source:"))
            .map(str::to_string)
            .collect();
        staged_refs.extend(staged.clone());
        for source_ref in &staged_refs {
            self.erase_staged_source(source_ref).await?;
            host_surfaces.push(("blob".into(), source_ref.clone(), "erased".into()));
        }
        let conversations: BTreeSet<u64> = suppressed
            .iter()
            .filter_map(|key| key.strip_prefix("formation:"))
            .filter_map(|id| id.parse().ok())
            .collect();
        for id in conversations {
            let state = if self.scrub_formation_conversation(id).await? {
                "erased"
            } else {
                "unavailable"
            };
            host_surfaces.push(("replay".into(), format!("formation:{id}"), state.into()));
        }
        host_surfaces.extend(self.scrub_element_copies(&erased_ids).await?);
        let scope = match input.mode {
            ForgetMode::PayloadOnly => "payload_only",
            ForgetMode::Semantic => "semantic_forgetting",
        };
        let (status, summary) = erase_outcome(partial, nexus_targets.len(), host_surfaces.len());
        self.finish_plan(
            namespace,
            receipt_ref,
            scope,
            nexus_targets,
            host_surfaces,
            source_roots,
            status,
            summary,
        )
        .await
    }

    /// Validates and retains the plan. `completed` is claimed only when the
    /// Nexus accepts the plan against its actual storage.
    #[allow(clippy::too_many_arguments)]
    async fn finish_plan(
        &self,
        namespace: &str,
        receipt_ref: &str,
        scope: &str,
        targets: Vec<Json>,
        host_surfaces: Vec<(String, String, String)>,
        mut source_roots: Vec<String>,
        mut status: ForgetStatus,
        mut summary: String,
    ) -> Result<(ForgetStatus, String, u64), KipError> {
        let sources_verified = status == ForgetStatus::Completed;
        source_roots.sort();
        source_roots.dedup();
        let seq = self.memory_seq().await?;
        let external: Vec<String> = self.delivered_bases(&targets).await;
        let mut plan = json!({
            "scope": scope,
            "basis_seq": seq,
            "source_event_refs": source_roots,
            "targets": targets,
            "external_exports": external,
            "status": match status {
                ForgetStatus::Completed => "completed",
                ForgetStatus::Partial => "partial",
                ForgetStatus::Blocked => "blocked",
                ForgetStatus::Pending => "pending",
            },
            "receipts": [receipt_ref],
        });
        if status == ForgetStatus::Completed
            && let Err(error) = self
                .memory
                .nexus()
                .system_session()
                .validate_erasure_plan(DEFAULT_SPACE, &plan)
                .await
        {
            status = ForgetStatus::Partial;
            summary = format!("the erasure could not be verified complete: {error}");
            plan["status"] = json!("partial");
        }
        if host_surfaces.iter().any(|(_, _, state)| state != "erased")
            && status == ForgetStatus::Completed
        {
            status = ForgetStatus::Partial;
            summary = "some host copies could not be verified erased yet; send the same request \
                       again under its idempotency key to clear them"
                .into();
            plan["status"] = json!("partial");
        }
        let id = &receipt_ref[5..];
        self.memory_interface
            .journal
            .put(
                &format!("plans/{id}"),
                &RetainedPlan {
                    plan_ref: plan_ref(receipt_ref),
                    namespace: namespace.to_string(),
                    receipt_ref: receipt_ref.to_string(),
                    plan,
                    host_surfaces,
                    sources_verified,
                },
                PutMode::Overwrite,
            )
            .await
            .map_err(kip_error)?;
        Ok((status, summary, seq))
    }

    /// Retained recall results that already delivered an erased element: the
    /// copies outside this Brain's guarantee (MI §4).
    async fn delivered_bases(&self, targets: &[Json]) -> Vec<String> {
        use futures::{StreamExt, TryStreamExt};
        let erased: BTreeSet<&str> = targets.iter().filter_map(|t| t["ref"].as_str()).collect();
        let mut found = Vec::new();
        let journal = &self.memory_interface.journal;
        let mut recalls = journal
            .keys("recalls/")
            .map_ok(|key| async move {
                let retained = journal.read::<Json>(&key).await.ok().flatten();
                Ok((key, retained))
            })
            .try_buffered(FORGET_SCAN_READS)
            .boxed();
        while let Ok(Some((key, retained))) = recalls.try_next().await {
            if found.len() >= 128 {
                break;
            }
            let Some(retained) = retained else {
                continue;
            };
            let delivered = retained.value["items"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|item| {
                    item[1]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|pin| pin[0].as_str().is_some_and(|id| erased.contains(id)))
                });
            if delivered && let Some(id) = key.strip_prefix("recalls/") {
                found.push(id.to_string());
            }
        }
        found
    }

    async fn held(&self, id: &str) -> bool {
        let Ok(parsed) = id.parse::<ElementId>() else {
            return false;
        };
        let Ok(element) = self.memory.nexus().store.get_element(parsed).await else {
            return false;
        };
        let retention = match &element {
            Element::Concept(r) => &r.retention,
            Element::Proposition(r) => &r.retention,
            Element::Assertion(r) => &r.retention,
            Element::Evidence(r) => &r.retention,
            Element::Activity(r) => &r.retention,
        };
        retention.get("legal_hold") == Some(&Json::Bool(true))
    }

    /// Assertions on a Proposition.
    async fn assertions_on(&self, proposition: &str) -> Result<Vec<String>, KipError> {
        let rows = self
            .execute_kip_readonly(crate::kip::request_with(
                "FIND(?a.id) WHERE { ?p PROPOSITION (id: :id) ?a ASSERTION {proposition: ?p} } LIMIT 128",
                crate::kip::param("id", proposition),
            ))
            .await
            .map_err(kip_error)?;
        Ok(crate::kip::ok_result(&rows)
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| {
                crate::agents::first_row(row.clone())
                    .as_str()
                    .map(str::to_string)
            })
            .collect())
    }

    /// Assertions that cite an Evidence element.
    async fn assertions_citing(&self, evidence: &str) -> Result<Vec<String>, KipError> {
        let referrers = self
            .memory
            .nexus()
            .store
            .referrers(DEFAULT_SPACE, evidence.parse()?)
            .await?;
        Ok(referrers
            .into_iter()
            .filter(|id| id.kind == anda_kip::ElementKind::Assertion)
            .map(|id| id.to_string())
            .collect())
    }

    /// Captured Evidence and newly created narrative memory owned by this
    /// source. Shared identity/option Concepts and updates are not owned.
    async fn targets_of_source(&self, source_ref: &str) -> Result<SourceTargets, KipError> {
        use futures::{StreamExt, TryStreamExt};
        let journal = &self.memory_interface.journal;
        let mut found = SourceTargets::default();
        let mut records = journal
            .keys("receipts/")
            .map_ok(|key| async move { journal.read::<intake::IntakeRecord>(&key).await })
            .try_buffer_unordered(FORGET_SCAN_READS)
            .boxed();
        while let Some(record) = records.try_next().await.map_err(kip_error)? {
            let Some(record) = record else {
                continue;
            };
            if record.value.source_ref.as_deref() != Some(source_ref) {
                continue;
            }
            if let Some(conversation) = record.value.conversation {
                found
                    .conversations
                    .insert(format!("formation:{conversation}"));
                let conversation_row = self
                    .memory
                    .get_conversation(conversation)
                    .await
                    .map_err(|e| kip_error(e.into()))?;
                let trace = intake::FormationTrace::resume(&conversation_row)
                    .0
                    .lock()
                    .clone();
                found.incomplete |= conversation_row.status
                    != anda_engine::memory::ConversationStatus::Completed
                    || trace.formed.len() >= 128;
                found.evidence.extend(trace.evidence);
                for reference in &trace.formed {
                    if let Ok(Element::Concept(row)) = self
                        .memory
                        .nexus()
                        .store
                        .get_element(reference.parse()?)
                        .await
                        && matches!(
                            row.schema_ref.rsplit('/').next(),
                            Some("Event" | "Insight" | "Experience" | "Commitment" | "SleepTask")
                        )
                    {
                        if trace.created.contains(reference) {
                            found.owned_concepts.insert(reference.clone());
                        } else {
                            found.incomplete = true;
                        }
                    }
                }
                for index in 1..=crate::kip::MAX_INGESTED_MESSAGES {
                    if let Some(id) = self
                        .memory
                        .nexus()
                        .store
                        .find_by_client_key(
                            DEFAULT_SPACE,
                            anda_kip::ElementKind::Evidence,
                            &format!("formation:conversation:{conversation}:{index}"),
                        )
                        .await?
                    {
                        found.evidence.insert(id.to_string());
                    }
                }
            }
            if let Some(result) = &record.value.result {
                for reference in result["memory_refs"].as_array().into_iter().flatten() {
                    if let Some(id) = reference.as_str().filter(|id| id.starts_with("E-")) {
                        found.evidence.insert(id.to_string());
                    }
                }
            }
        }
        Ok(found)
    }

    /// Collects the claims' source Evidence, Activity-linked owned dependents
    /// and candidate orphan `Choice` Concepts, in that order, before
    /// `product_delete` purges the Proposition and Activity rows.
    async fn semantic_closure_before_delete(
        &self,
        claims: &[String],
        evidence_targets: &[String],
    ) -> Result<(BTreeSet<String>, BTreeSet<String>, BTreeSet<String>), KipError> {
        let nexus = self.memory.nexus();
        let mut seed_evidence: BTreeSet<String> = evidence_targets.iter().cloned().collect();
        let mut owned_dependents: BTreeSet<String> = BTreeSet::new();
        let mut candidate_choices: BTreeSet<String> = BTreeSet::new();

        let inspect_proposition_choice = async |prop_id: &str, choices: &mut BTreeSet<String>| {
            if let Ok(parsed) = prop_id.parse::<ElementId>()
                && let Ok(Element::Proposition(prop)) = nexus.store.get_element(parsed).await
                && let Some(obj_id) = prop.object.as_str().or_else(|| prop.object["id"].as_str())
                && let Ok(obj_parsed) = obj_id.parse::<ElementId>()
                && obj_parsed.kind == anda_kip::ElementKind::Concept
                && let Ok(Element::Concept(c)) = nexus.store.get_element(obj_parsed).await
                && c.schema_ref.rsplit('/').next() == Some("Choice")
            {
                choices.insert(obj_id.to_string());
            }
        };

        for claim in claims {
            if let Ok(parsed) = claim.parse::<ElementId>()
                && let Ok(Element::Assertion(row)) = nexus.store.get_element(parsed).await
            {
                seed_evidence.extend(row.evidence_ids.iter().cloned());
                inspect_proposition_choice(&row.proposition_id, &mut candidate_choices).await;
            }
        }
        for ev_id in &seed_evidence {
            if let Ok(parsed) = ev_id.parse::<ElementId>()
                && let Ok(refs) = nexus.store.referrers(DEFAULT_SPACE, parsed).await
            {
                for r in refs {
                    if let Ok(Element::Assertion(row)) = nexus.store.get_element(r).await {
                        inspect_proposition_choice(&row.proposition_id, &mut candidate_choices)
                            .await;
                    }
                }
            }
        }

        let is_owned_narrative = |type_name: &str| {
            matches!(
                type_name,
                "Event" | "Insight" | "Experience" | "ExperienceStep" | "Commitment" | "SleepTask"
            )
        };

        let mut queue: Vec<(String, bool)> =
            seed_evidence.iter().map(|id| (id.clone(), false)).collect();
        let mut visited: BTreeSet<(String, bool)> = BTreeSet::new();
        while let Some((cur_id, from_output)) = queue.pop() {
            if visited.len() >= 256 || !visited.insert((cur_id.clone(), from_output)) {
                continue;
            }
            let Ok(parsed) = cur_id.parse::<ElementId>() else {
                continue;
            };
            let Ok(cur_el) = nexus.store.get_element(parsed).await else {
                continue;
            };
            if cur_el.state() == "purged" {
                continue;
            }
            if from_output {
                match &cur_el {
                    Element::Concept(c) => {
                        let type_name = c.schema_ref.rsplit('/').next().unwrap_or("");
                        if is_owned_narrative(type_name) {
                            owned_dependents.insert(cur_id.clone());
                        } else if !matches!(type_name, "Person" | "Organization" | "SelfModel") {
                            candidate_choices.insert(cur_id.clone());
                        }
                    }
                    Element::Activity(act) => {
                        owned_dependents.insert(cur_id.clone());
                        for out in &act.outputs {
                            if let Some(out_id) = out.as_str().or_else(|| out["id"].as_str()) {
                                queue.push((out_id.to_string(), true));
                            }
                        }
                    }
                    Element::Assertion(_) | Element::Proposition(_) | Element::Evidence(_) => {
                        owned_dependents.insert(cur_id.clone());
                    }
                }
            }

            let expand_refs = matches!(
                cur_el,
                Element::Evidence(_)
                    | Element::Activity(_)
                    | Element::Assertion(_)
                    | Element::Proposition(_)
            ) || owned_dependents.contains(&cur_id);
            if !expand_refs {
                continue;
            }

            let Ok(referrers) = nexus.store.referrers(DEFAULT_SPACE, parsed).await else {
                continue;
            };
            for ref_id in referrers {
                let Ok(ref_el) = nexus.store.get_element(ref_id).await else {
                    continue;
                };
                if ref_el.state() == "purged" {
                    continue;
                }
                let rid = ref_id.to_string();
                match &ref_el {
                    Element::Activity(act) => {
                        owned_dependents.insert(rid.clone());
                        queue.push((rid, false));
                        for out in &act.outputs {
                            if let Some(out_id) = out.as_str().or_else(|| out["id"].as_str()) {
                                queue.push((out_id.to_string(), true));
                            }
                        }
                    }
                    Element::Concept(c) => {
                        if is_owned_narrative(c.schema_ref.rsplit('/').next().unwrap_or("")) {
                            owned_dependents.insert(rid.clone());
                            queue.push((rid, false));
                        }
                    }
                    Element::Assertion(_) | Element::Proposition(_) => {
                        if owned_dependents.contains(&cur_id) {
                            owned_dependents.insert(rid.clone());
                            queue.push((rid, false));
                        }
                    }
                    Element::Evidence(_) => {}
                }
            }
        }
        Ok((seed_evidence, owned_dependents, candidate_choices))
    }

    /// Deletes one claim's closure through the product path, returning the
    /// erased targets and the source keys it suppressed.
    async fn product_delete(
        self: &Arc<Self>,
        receipt_ref: &str,
        claim: &str,
    ) -> Result<(Vec<(String, String)>, BTreeSet<String>), BoxError> {
        let record = self.product_record(claim).await?;
        let operation_id = format!("mi-{}-{}", &receipt_ref[5..21], claim.replace('-', ""));
        let caller = crate::agents::SELF_USER_ID;
        let prepared = self
            .product_prepare(
                caller,
                ChangeInput {
                    operation_id: operation_id.clone(),
                    record_id: claim.to_string(),
                    expected_revision: record.revision,
                    kind: ChangeKind::Delete,
                    new_value: None,
                },
            )
            .await?;
        let confirmed = self
            .product_commit(caller, operation_id, prepared.preview_digest.clone())
            .await?;
        if confirmed.state != "confirmed" {
            return Err(confirmed
                .error
                .unwrap_or_else(|| "memory change did not confirm".into())
                .into());
        }
        Ok((
            confirmed
                .preview
                .targets
                .iter()
                .map(|t| (t.id.clone(), t.kind.clone()))
                .collect(),
            confirmed.preview.excluded_sources.clone(),
        ))
    }

    /// Excludes sources from Formation, so an erased source is never
    /// re-ingested (the forget tombstone).
    pub(crate) async fn suppress_sources(&self, keys: &BTreeSet<String>) -> Result<(), KipError> {
        let _guard = self.product_control.gate.write().await;
        let mut control = self.product_control.snapshot();
        let before = control.suppressed.len();
        control.suppressed.extend(keys.iter().cloned());
        if control.suppressed.len() == before {
            return Ok(());
        }
        if control.suppressed.len() > 100_000 {
            return Err(KipError::result_limit_exceeded(
                "source suppression capacity exhausted",
            ));
        }
        self.product_control.save(control).await.map_err(kip_error)
    }

    /// Replaces a Formation conversation's copy of its source with a
    /// redaction marker, keeping the processing record.
    async fn scrub_formation_conversation(&self, id: u64) -> Result<bool, KipError> {
        if self
            .memory_interface
            .conformance
            .pause_forget_host_scrub
            .load(Ordering::Relaxed)
        {
            return Ok(false);
        }
        let Ok(conversation) = self.memory.get_conversation(id).await else {
            return Ok(false);
        };
        if conversation.messages.is_empty() {
            return Ok(true);
        }
        let mut changes = std::collections::BTreeMap::new();
        changes.insert("messages".to_string(), anda_db::query::Fv::Array(vec![]));
        self.memory
            .update_conversation(id, changes)
            .await
            .map_err(|e| KipError::internal_error(e.to_string()))?;
        Ok(self
            .memory
            .get_conversation(id)
            .await
            .map(|c| c.messages.is_empty())
            .unwrap_or(false))
    }

    /// Clears the host's copies of erased elements: agent transcripts, usage
    /// rows and cached misses.
    async fn scrub_element_copies(
        &self,
        erased: &BTreeSet<String>,
    ) -> Result<Vec<(String, String, String)>, KipError> {
        if erased.is_empty() {
            return Ok(Vec::new());
        }
        let mut surfaces = self.scrub_transcripts(erased).await?;
        let mut ledger_state = "erased";
        for id in erased {
            if let Err(err) = self.ledger.forget_entity(id).await {
                log::warn!(target: "brain", "forget could not clear usage for {id}: {err}");
                ledger_state = "pending";
            }
        }
        self.miss_cache.clear();
        surfaces.push(("cache".into(), "usage-ledger".into(), ledger_state.into()));
        Ok(surfaces)
    }

    /// Clears what agent transcripts kept of the erased elements: a pass
    /// records the rows it read, so any transcript that names one may hold its
    /// content. Returns one host surface per collection.
    ///
    /// A Formation conversation opens with its own source. That is no copy of
    /// the erased memory, and the claims formed from it are verified against
    /// it, so only the pass recorded after it is cleared. A pass still running
    /// would write its transcript back; it is reported and left alone, as is a
    /// conversation that could not be read.
    async fn scrub_transcripts(
        &self,
        erased: &BTreeSet<String>,
    ) -> Result<Vec<(String, String, String)>, KipError> {
        use anda_db::error::DBError;
        use anda_engine::memory::{Conversation, ConversationStatus};
        use futures::StreamExt;

        // The next pass must not carry them over as context either.
        self.formation.clear_history();
        self.recall.clear_history();
        self.maintenance.clear_history();

        // Intermediate turns are persisted only every few rounds. Until a
        // pass finishes even a transcript with no matching id can be stale.
        let mut surfaces = Vec::new();
        for (name, collection, kept, active) in [
            (
                "formation",
                &self.conversations,
                1,
                self.formation.processing_id(),
            ),
            (
                "maintenance",
                &self.maintenance.conversations_collection,
                0,
                self.maintenance.processing_id(),
            ),
            ("recall", &self.recall.conversations_collection, 0, 0),
        ] {
            let recalling = name == "recall" && self.recall.is_processing();
            let mut naming = futures::stream::iter(collection.ids())
                .map(|id| async move {
                    let conversation: Conversation = match collection.get_as(id).await {
                        Ok(conversation) => conversation,
                        Err(DBError::NotFound { .. }) => return Ok(None),
                        Err(err) => return Err(err),
                    };
                    let running = (id == active
                        && !matches!(
                            conversation.status,
                            ConversationStatus::Completed | ConversationStatus::Cancelled
                        ))
                        || (recalling && conversation.status == ConversationStatus::Working);
                    let names = conversation
                        .messages
                        .iter()
                        .skip(kept)
                        .any(|message| names_any(message, erased));
                    Ok((running || names).then_some((conversation, running)))
                })
                .buffer_unordered(FORGET_SCAN_READS);
            let (mut scrubbed, mut left) = (0u64, 0u64);
            while let Some(conversation) = naming.next().await {
                let (mut conversation, running) = match conversation {
                    Ok(Some(conversation)) => conversation,
                    Ok(None) => continue,
                    Err(err) => {
                        log::warn!(target: "brain", "forget could not read a {name} transcript: {err}");
                        left += 1;
                        continue;
                    }
                };
                if running {
                    left += 1;
                    continue;
                }
                conversation.messages.truncate(kept);
                let messages = conversation
                    .to_changes()
                    .map_err(|e| KipError::internal_error(e.to_string()))?
                    .remove("messages")
                    .ok_or_else(|| KipError::internal_error("conversation has no messages"))?;
                collection
                    .update(
                        conversation._id,
                        std::collections::BTreeMap::from([("messages".to_string(), messages)]),
                    )
                    .await
                    .map_err(|e| KipError::internal_error(e.to_string()))?;
                scrubbed += 1;
            }
            surfaces.push((
                "summary".into(),
                format!("{name}-transcripts:{scrubbed}"),
                "erased".into(),
            ));
            if left > 0 {
                surfaces.push((
                    "summary".into(),
                    format!("{name}-transcripts-left:{left}"),
                    "pending".into(),
                ));
            }
        }
        Ok(surfaces)
    }
}

/// Whether a stored message names one of the elements. Ids are compared whole,
/// inside each string: a tool output may carry its rows as JSON text, and a
/// model writes an id bare.
fn names_any(value: &Json, ids: &BTreeSet<String>) -> bool {
    match value {
        Json::String(text) => text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .any(|word| ids.contains(word)),
        Json::Array(items) => items.iter().any(|item| names_any(item, ids)),
        Json::Object(fields) => fields
            .iter()
            .any(|(key, value)| ids.contains(key) || names_any(value, ids)),
        _ => false,
    }
}

fn plan_ref(receipt_ref: &str) -> String {
    format!(
        "plan-{}",
        receipt_ref.strip_prefix("rcpt-").unwrap_or(receipt_ref)
    )
}
