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
            .rows(kip::request_with(
                format!("FIND(?c) WHERE {{ ?c CONCEPT {{id: :id}} }} AS OF SEQ {snapshot} LIMIT 1"),
                kip::param("id", target),
            ))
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
            r#"AS OF SEQ {snapshot}{time}
            WITH EPISTEMIC {{policy: "kip:memory-default", purpose: "memory_recall", risk: "low", context_refs: :contexts, explanation: "ledger"}}"#
        );
        // Rank distinct Propositions by their newest in-scope recording. Keep
        // an unasserted tuple with its insufficient belief.
        let query = format!(
            r#"FIND(?p, ?b, MAX(?a.asserted_at), ?p.id) WHERE {{
            ?p (:entity, ?predicate, ?object) UNION {{ ?p (?subject, ?predicate, :entity) }}
            OPTIONAL {{ ?a ASSERTION {{proposition: ?p}} }}
            FILTER(IS_NULL(?a._system.recording_validity.status) || ?a._system.recording_validity.status != "invalidated")
            NOT {{ FILTER(IS_NOT_NULL(?a)) ?edge STRUCTURAL (?a, "context", ?ctx) FILTER(!IN(?edge.target.id, :contexts)) }}
            ?b BELIEF (?p)
        }} {projection} ORDER BY MAX(?a.asserted_at) DESC, ?p.id ASC LIMIT {}"#,
            CHANNEL_LIMIT + 1
        );
        let claims = self.rows(kip::request_with(query, params.clone())).await?;
        let basis = match claims.first() {
            Some(row) => row[1]["basis"].clone(),
            // Even an empty briefing can be expanded at its actual policy, scope and time.
            None => {
                let query = format!(
                    r#"FIND(?b.basis) WHERE {{ ?b BELIEF (:entity, "same_as", :entity) }} {projection}"#
                );
                self.rows(kip::request_with(query, params))
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| KipError::internal_error("missing entity projection basis"))?
            }
        };
        let mut truncated = claims.len() > CHANNEL_LIMIT;
        let mut items = Vec::new();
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
        let response = self
            .execute_kip_readonly(kip::request_with(command, kip::param("name", name)))
            .await
            .map_err(kip_error)?;
        if !kip::succeeded(&response) {
            return Err(kip::response_error(
                &response,
                "entity evidence search failed",
            ));
        }
        if response
            .results
            .first()
            .and_then(|r| r.context.as_ref())
            .and_then(|c| c.snapshot_seq)
            != Some(snapshot)
        {
            return Err(KipError::unsupported_capability(
                "the evidence index is unavailable at this snapshot",
            ));
        }
        Ok(kip::ok_result(&response)
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default())
    }
}
