//! The bounded entity plan for a target-only answer or action briefing (MI §4).
use super::*;
use std::collections::BTreeSet;

impl Space {
    pub(super) async fn entity_items(
        &self,
        cache: &ReadCache,
        target: &str,
        scope: &ResolvedScope,
        valid_at: Option<&str>,
        snapshot: u64,
    ) -> Result<(Vec<Candidate>, Plan, Json), KipError> {
        let as_of = Some(snapshot);
        let entity = self
            .rows_as_of(as_of, |at| {
                kip::request_with(
                    format!("FIND(?c) WHERE {{ ?c CONCEPT {{id: :id}} }}{at} LIMIT 1"),
                    kip::param("id", target),
                )
            })
            .await?
            .into_iter()
            .next()
            .filter(|row| {
                let (task, contexts) = concept_scope(row);
                row["_system"]["state"] == "active" && scope.admits(task.as_deref(), &contexts)
            })
            .ok_or_else(|| KipError::not_found_or_not_visible("entity not found"))?;
        let mut params = kip::param("entity", json!({"id": target}));
        // An as-yet unused scope handle has no Concept to pass to BELIEF.
        let contexts: Vec<_> = scope
            .contexts
            .iter()
            .filter(|id| !id.starts_with("unbound:"))
            .collect();
        params.insert("contexts".into(), json!(contexts));
        let time = if let Some(at) = valid_at {
            params.insert("valid_at".into(), json!(at));
            " FOR TIME :valid_at"
        } else {
            ""
        };
        let projection = format!(
            r#"{time}
            WITH EPISTEMIC {{policy: "kip:memory-default", purpose: "memory_recall", risk: "low", context_refs: :contexts, explanation: "ledger"}}"#
        );
        // Rank distinct Propositions by their newest in-scope recording. Keep
        // an unasserted tuple with its insufficient belief.
        let claims_query = |at: &str| {
            format!(
                r#"FIND(?p, ?b, MAX(?a.asserted_at), ?p.id) WHERE {{
            ?p (:entity, ?predicate, ?object) UNION {{ ?p (?subject, ?predicate, :entity) }}
            OPTIONAL {{ ?a ASSERTION {{proposition: ?p}} }}
            FILTER(IS_NULL(?a._system.recording_validity.status) || ?a._system.recording_validity.status != "invalidated")
            NOT {{ FILTER(IS_NOT_NULL(?a)) ?edge STRUCTURAL (?a, "context", ?ctx) FILTER(!IN(?edge.target.id, :contexts)) }}
            ?b BELIEF (?p)
        }}{at}{projection} ORDER BY MAX(?a.asserted_at) DESC, ?p.id ASC LIMIT {}"#,
                CHANNEL_LIMIT + 1
            )
        };
        let claims = self
            .rows_as_of(as_of, |at| {
                kip::request_with(claims_query(at), params.clone())
            })
            .await?;
        let basis = match claims.first() {
            Some(row) => row[1]["basis"].clone(),
            // Even an empty briefing can be expanded at its actual policy, scope and time.
            None => {
                self.rows_as_of(as_of, |at| {
                    kip::request_with(
                        format!(
                            r#"FIND(?b.basis) WHERE {{ ?b BELIEF (:entity, "same_as", :entity) }}{at}{projection}"#
                        ),
                        params.clone(),
                    )
                })
                .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| KipError::internal_error("missing entity projection basis"))?
            }
        };
        let mut truncated = claims.len() > CHANNEL_LIMIT;
        let mut items = Vec::new();
        if let Some(self_item) =
            super::concept_item(&entity, false, false, self.serves_learning_standing())
        {
            items.push(self_item);
        }
        let mut cited = BTreeSet::new();
        for parts in claims.into_iter().take(CHANNEL_LIMIT) {
            let (p, belief) = (&parts[0], &parts[1]);
            let Some(id) = p["id"].as_str() else { continue };
            cache
                .rows
                .lock()
                .insert((id.to_owned(), as_of), Some(p.clone()));
            let mut refs = BTreeSet::new();
            let mut pins = vec![(id.to_string(), version_of(p))];
            for side in ["support", "opposition"] {
                for source in belief[side]["root_groups"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|g| g["evidence"].as_array().into_iter().flatten())
                    .filter_map(reference_id)
                {
                    if refs.contains(source) {
                        continue;
                    }
                    let Some(e) = self.cached_row(cache, source, as_of).await else {
                        continue;
                    };
                    let (task, contexts) = concept_scope(&e);
                    if e["kind"] != "evidence"
                        || e["_system"]["state"] != "active"
                        || !scope.admits(task.as_deref(), &contexts)
                    {
                        continue;
                    }
                    if refs.len() == 32 {
                        truncated = true;
                        break;
                    }
                    refs.insert(source.to_owned());
                    cited.insert(source.to_owned());
                    pins.push((source.to_owned(), version_of(&e)));
                }
            }
            let (subject, object) = tokio::join!(
                self.endpoint_text(cache, &p["subject"], scope, as_of),
                self.endpoint_text(cache, &p["object"], scope, as_of)
            );
            items.push(Candidate {
                item: MemoryItem {
                    reference: String::new(),
                    text: truncate(
                        &format!(
                            "{} · {} · {}",
                            subject,
                            local(p["predicate_ref"].as_str().unwrap_or("?")),
                            object
                        ),
                        4096,
                    ),
                    role: ItemRole::Fact,
                    epistemic_status: status_of(belief["status"].as_str().unwrap_or("")),
                    evidence_refs: refs.into_iter().collect(),
                    action_eligible: false,
                    standing: None,
                },
                pins,
                required: false,
            });
        }
        let mut plan = Plan::exact(truncated);
        if let Some(name) = entity["name"].as_str().filter(|s| !s.trim().is_empty()) {
            // Unresolved sources can mention an entity without an attached Assertion.
            match self.entity_source_hits(name, snapshot).await {
                Ok(hits) => {
                    plan = Plan::exact(truncated || hits.len() > SEARCH_LIMIT);
                    for row in hits.into_iter().take(SEARCH_LIMIT) {
                        let Some(id) = row["id"].as_str() else {
                            continue;
                        };
                        if cited.contains(id) || row["lifecycle"]["status"] == "corrected" {
                            continue;
                        }
                        cache
                            .rows
                            .lock()
                            .insert((id.to_owned(), as_of), Some(row.clone()));
                        if let Some(Some(item)) =
                            self.cited_item(cache, id, scope, valid_at, as_of).await
                        {
                            items.push(item);
                        }
                    }
                }
                Err(_) => plan = Plan::failed("unsupported"),
            }
            plan.exact = false;
        }
        Ok((items, plan, basis))
    }
    // SEARCH uses the live index. Accept its hits only at the briefing's pinned sequence.
    async fn entity_source_hits(&self, name: &str, snapshot: u64) -> Result<Vec<Json>, KipError> {
        let command = format!(
            "FIND(?e) WHERE {{ ?e SEARCH EVIDENCE :name LIMIT {} }}",
            SEARCH_LIMIT + 1
        );
        self.rows_at(
            kip::request_with(command, kip::param("name", name)),
            Some(snapshot),
        )
        .await
    }

    /// Deterministic, zero-model resume briefing plan for query-less, target-less
    /// `recall({ mode: "resume" })` (MI §4, MIF-022).
    pub(super) async fn resume_items(
        &self,
        cache: &ReadCache,
        scope: &ResolvedScope,
        valid_at: Option<&str>,
        snapshot: u64,
    ) -> Result<(Vec<Candidate>, Plan, Option<Json>), KipError> {
        const SKIP_ANCHOR_TYPES: &[&str] = &[
            "Choice",
            "Event",
            "Experience",
            "ExperienceStep",
            "Insight",
            "Commitment",
            "WorkingState",
            "SleepTask",
            "Watch",
            "Skill",
            "SkillRevision",
            "SelfModel",
            "Note",
            "Option",
            "Person",
        ];
        const ANCHOR_CLAIM_LIMIT: usize = 12;

        let as_of = Some(snapshot);
        let newest = |type_ref: &'static str, filter: &'static str, keep: usize| {
            self.newest_in_scope(cache, scope, as_of, type_ref, filter, keep)
        };
        let (working_states, self_models, insights, persons, type_rows) = tokio::join!(
            newest("WorkingState", "", 4),
            newest("SelfModel", "", 3),
            newest(
                "Insight",
                " FILTER(IS_NULL(?c.attributes.insight_class) || ?c.attributes.insight_class != \"constraint\")",
                8,
            ),
            newest("Person", "", 8),
            self.rows(kip::request("LIST TYPES LIMIT 100")),
        );

        let mut truncated = false;
        let mut candidates: Vec<Candidate> = Vec::new();
        let learning_standing = self.serves_learning_standing();
        for page in [working_states, self_models, insights] {
            let (rows, left_out) = page?;
            truncated |= left_out;
            candidates.extend(
                rows.iter()
                    .filter_map(|row| super::concept_item(row, false, true, learning_standing)),
            );
        }

        let (self_persons, human_persons): (Vec<_>, Vec<_>) = persons?
            .0
            .into_iter()
            .partition(|row| row["key"] == "$self" || row["name"] == "$self");

        let mut domain_entities = Vec::new();
        if human_persons.len() < 3
            && let Ok(types) = type_rows
        {
            let mut domain_refs: Vec<String> = Vec::new();
            for entry in types {
                let type_ref = entry["ref"]
                    .as_str()
                    .or_else(|| entry["local_name"].as_str())
                    .unwrap_or("");
                let local_name = entry["local_name"]
                    .as_str()
                    .unwrap_or_else(|| local(type_ref));
                if !type_ref.is_empty()
                    && !local_name.is_empty()
                    && !SKIP_ANCHOR_TYPES.contains(&local_name)
                    && !domain_refs.iter().any(|r| r == type_ref)
                {
                    domain_refs.push(type_ref.to_string());
                }
            }
            let domain_pages = futures::future::join_all(
                domain_refs
                    .iter()
                    .take(4)
                    .map(|type_ref| self.newest_in_scope(cache, scope, as_of, type_ref, "", 3)),
            )
            .await;
            for (rows, _) in domain_pages.into_iter().flatten() {
                domain_entities.extend(rows);
            }
            domain_entities.sort_by_key(|r| {
                std::cmp::Reverse(r["_system"]["space_seq"].as_u64().unwrap_or(0))
            });
        }

        let anchors: Vec<String> = human_persons
            .into_iter()
            .chain(domain_entities)
            .chain(self_persons)
            .filter_map(|r| r["id"].as_str().map(str::to_string))
            .take(3)
            .collect();

        let contexts: Vec<_> = scope
            .contexts
            .iter()
            .filter(|id| !id.starts_with("unbound:"))
            .collect();
        let time = if valid_at.is_some() {
            " FOR TIME :valid_at"
        } else {
            ""
        };
        let projection = format!(
            r#"{time}
            WITH EPISTEMIC {{policy: "kip:memory-default", purpose: "memory_recall", risk: "low", context_refs: :contexts, explanation: "ledger"}}"#
        );

        let anchor_batches = futures::future::join_all(anchors.iter().map(|anchor| {
            let mut params = kip::param("entity", json!({"id": anchor}));
            params.insert("contexts".into(), json!(&contexts));
            if let Some(at) = valid_at {
                params.insert("valid_at".into(), json!(at));
            }
            let projection = &projection;
            async move {
                let claims_query = |at: &str| {
                    format!(
                        r#"FIND(?p, ?b, MAX(?a.asserted_at), ?p.id) WHERE {{
                ?p (:entity, ?predicate, ?object) UNION {{ ?p (?subject, ?predicate, :entity) }}
                OPTIONAL {{ ?a ASSERTION {{proposition: ?p}} }}
                FILTER(IS_NULL(?a._system.recording_validity.status) || ?a._system.recording_validity.status != "invalidated")
                NOT {{ FILTER(IS_NOT_NULL(?a)) ?edge STRUCTURAL (?a, "context", ?ctx) FILTER(!IN(?edge.target.id, :contexts)) }}
                ?b BELIEF (?p)
            }}{at}{projection} ORDER BY MAX(?a.asserted_at) DESC, ?p.id ASC LIMIT {}"#,
                        ANCHOR_CLAIM_LIMIT + 1
                    )
                };
                self.rows_as_of(as_of, |at| {
                    kip::request_with(claims_query(at), params.clone())
                })
                .await
            }
        }))
        .await;

        let mut first_basis: Option<Json> = None;
        for batch in anchor_batches {
            let claims = batch?;
            if claims.len() > ANCHOR_CLAIM_LIMIT {
                truncated = true;
            }
            if first_basis.is_none()
                && let Some(first) = claims.first()
                && first[1].get("basis").is_some()
            {
                first_basis = Some(first[1]["basis"].clone());
            }
            for parts in claims.into_iter().take(ANCHOR_CLAIM_LIMIT) {
                let (p, belief) = (&parts[0], &parts[1]);
                let status = status_of(belief["status"].as_str().unwrap_or(""));
                if status == EpistemicStatus::Insufficient {
                    continue;
                }
                let Some(id) = p["id"].as_str() else {
                    continue;
                };
                cache
                    .rows
                    .lock()
                    .insert((id.to_owned(), as_of), Some(p.clone()));

                let mut unique_sources = Vec::new();
                for side in ["support", "opposition"] {
                    for source in belief[side]["root_groups"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .flat_map(|g| g["evidence"].as_array().into_iter().flatten())
                        .filter_map(reference_id)
                    {
                        if !unique_sources.contains(&source) {
                            unique_sources.push(source);
                        }
                    }
                }
                let fetched_evidence = futures::future::join_all(
                    unique_sources
                        .iter()
                        .map(|source| self.cached_row(cache, source, as_of)),
                )
                .await;

                let mut refs = BTreeSet::new();
                let mut pins = vec![(id.to_string(), version_of(p))];
                for (source, ev_opt) in unique_sources.into_iter().zip(fetched_evidence) {
                    let Some(e) = ev_opt else {
                        continue;
                    };
                    let (task, ev_contexts) = concept_scope(&e);
                    if e["kind"] != "evidence"
                        || e["_system"]["state"] != "active"
                        || !scope.admits(task.as_deref(), &ev_contexts)
                    {
                        continue;
                    }
                    if refs.len() == 32 {
                        truncated = true;
                        break;
                    }
                    refs.insert(source.to_owned());
                    pins.push((source.to_owned(), version_of(&e)));
                }
                if candidates.iter().any(|c| c.pins.first() == pins.first()) {
                    continue;
                }
                let (subject, object) = tokio::join!(
                    self.endpoint_text(cache, &p["subject"], scope, as_of),
                    self.endpoint_text(cache, &p["object"], scope, as_of)
                );
                candidates.push(Candidate {
                    item: MemoryItem {
                        reference: String::new(),
                        text: truncate(
                            &format!(
                                "{} · {} · {}",
                                subject,
                                local(p["predicate_ref"].as_str().unwrap_or("?")),
                                object
                            ),
                            4096,
                        ),
                        role: ItemRole::Fact,
                        epistemic_status: status,
                        evidence_refs: refs.into_iter().collect(),
                        action_eligible: false,
                        standing: None,
                    },
                    pins,
                    required: false,
                });
            }
        }
        // Which subjects to report on is a bounded choice, not a full read.
        let mut plan = Plan::exact(truncated);
        plan.exact = false;
        Ok((candidates, plan, first_basis))
    }

    /// The newest `keep` Concepts of a type that the scope admits, and whether
    /// any were left out. Scope is checked on the rows, so the read looks a
    /// whole channel page deep: what other tasks wrote since must not push
    /// this task's own state out of sight.
    async fn newest_in_scope(
        &self,
        cache: &ReadCache,
        scope: &ResolvedScope,
        as_of: Option<u64>,
        type_ref: &str,
        filter: &str,
        keep: usize,
    ) -> Result<(Vec<Json>, bool), KipError> {
        let rows = self
            .rows_as_of(as_of, |at| {
                kip::request_with(
                    format!(
                        "FIND(?c) WHERE {{ ?c CONCEPT {{type: :type}}{filter} }}{at} \
                         ORDER BY ?c._system.space_seq DESC LIMIT {}",
                        CHANNEL_LIMIT + 1
                    ),
                    kip::param("type", type_ref),
                )
            })
            .await?;
        let mut left_out = rows.len() > CHANNEL_LIMIT;
        let mut kept = Vec::new();
        for row in rows.into_iter().take(CHANNEL_LIMIT) {
            let (task, contexts) = concept_scope(&row);
            if row["_system"]["state"] != "active" || !scope.admits(task.as_deref(), &contexts) {
                continue;
            }
            if kept.len() == keep {
                left_out = true;
                break;
            }
            if let Some(id) = row["id"].as_str() {
                cache
                    .rows
                    .lock()
                    .insert((id.to_owned(), as_of), Some(row.clone()));
            }
            kept.push(row);
        }
        Ok((kept, left_out))
    }
}
