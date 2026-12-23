//! The dream self-test (plan M7): after a maintenance cycle, sample recent
//! memories and ask whether search can still surface them.
//!
//! A memory that exists but cannot be found is a memory the Brain will never
//! use, and nothing else in the system notices that. A miss files a
//! `consolidate` SleepTask for the next cycle, keyed by the Concept it is
//! about, so re-encoding happens where the words a person would search for
//! are chosen — not here.

use super::*;

impl Space {
    /// Fires the dream self-test in the background (plan M7); called after a
    /// maintenance cycle completes. Skipped when disabled by policy or when
    /// a pass is already running.
    pub(super) fn kick_memory_self_test(self: &Arc<Self>) {
        if self.memory_policy().self_test_queries_per_cycle == 0 {
            return;
        }
        let space = self.clone();
        self.tasks.spawn(async move {
            match space.run_memory_self_test(unix_ms()).await {
                Ok(Some(report)) => {
                    log::info!(
                        target: "brain",
                        space_id = space.id,
                        report:serde = report;
                        "memory self-test completed"
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    log::warn!(
                        target: "brain",
                        space_id = space.id;
                        "memory self-test failed: {err:?}"
                    );
                }
            }
        });
    }

    /// The dream self-test (plan M7): sample memories the brain has not probed
    /// yet, generate one natural query each (single LLM call), and check
    /// whether search actually surfaces them. Ungroundable memories become
    /// SleepTasks the next full maintenance re-encodes. Self-test retrievals
    /// count only into `self_test_count` — never into usage reinforcement.
    ///
    /// KIP 1.x stamped `metadata.self_tested_at` on each sampled link so the
    /// next pass would skip it. A Proposition is immutable and carries no
    /// metadata, so coverage is paced by a Proposition-id cursor instead: each
    /// pass reads the window after the last one and parks the cursor at its
    /// end, wrapping around once the horizon has passed. The bookkeeping that
    /// remains — which memories were tested, and how often — lives in the usage
    /// ledger, where it never touches cognition at all.
    ///
    /// Returns `None` when disabled, already running, or nothing qualifies.
    pub(super) async fn run_memory_self_test(
        &self,
        now_ms: u64,
    ) -> Result<Option<SelfTestReport>, BoxError> {
        let Ok(_guard) = self.self_test_lock.try_lock() else {
            return Ok(None);
        };
        let policy = self.memory_policy();
        let budget = policy.self_test_queries_per_cycle as usize;
        if budget == 0 {
            return Ok(None);
        }

        // 1) Sample the next window of Propositions, straight from the id
        // index: a KQL window over the whole graph would load every tuple.
        let cursor: SelfTestCursor = self
            .db
            .get_extension_as("memory_self_test_cursor")
            .unwrap_or_default();
        let window = budget.saturating_mul(4);
        let sampled = self.self_test_window(cursor.after_id, window).await?;

        // A short window means the cursor has reached the end of the graph.
        // Park it back at zero so coverage cycles — but only once the retest
        // horizon has passed, or a small graph would re-test the same handful
        // of memories on every cycle and burn its whole token budget doing it.
        let reached_end = sampled.len() < window;
        let sampled_after = sampled.last().copied().unwrap_or(cursor.after_id);

        // Prefer memories with no usage evidence at all: recalled ones are
        // proven groundable, already-tested ones had their chance.
        let mut candidates = Vec::new();
        for row_id in sampled {
            let usage = self.ledger.get(&format!("P-{row_id}")).await?;
            if usage.as_ref().is_none_or(|row| {
                row.recall_count == 0
                    && (row.self_test_count == 0
                        || now_ms.saturating_sub(row.last_self_test_at.unwrap_or(0))
                            >= SELF_TEST_RETEST_MS)
            }) && let Some(candidate) = self.self_test_candidate(row_id).await?
            {
                candidates.push(candidate);
            }
            if candidates.len() >= budget {
                break;
            }
        }
        if candidates.is_empty() {
            let wrap =
                reached_end && now_ms.saturating_sub(cursor.cycled_at) >= SELF_TEST_RETEST_MS;
            self.db
                .save_extension_from(
                    "memory_self_test_cursor".into(),
                    &SelfTestCursor {
                        after_id: if wrap { 0 } else { sampled_after },
                        cycled_at: if wrap { now_ms } else { cursor.cycled_at },
                    },
                )
                .await?;
            return Ok(None);
        }

        // Count the exact host request text with the pinned encoding. Provider
        // framing/accounting can differ; this is not a provider billing quote.
        let request = self_test_request(&mut candidates, policy.self_test_token_budget)?;
        let output = assess::AssessContext::complete(self, request).await?;
        let queries: SelfTestQueries = assess::parse_json_payload(&output.content)?;
        let mut report = SelfTestReport {
            tested_at: now_ms,
            usage: output.usage,
            ..Default::default()
        };
        let budget_tokens = report
            .usage
            .input_tokens
            .saturating_add(report.usage.output_tokens);
        if budget_tokens > policy.self_test_token_budget {
            log::warn!(
                target: "brain",
                space_id = self.id;
                "memory self-test used {budget_tokens} tokens, over policy budget {}",
                policy.self_test_token_budget
            );
        }

        // 3) Deterministic grounding check: does search surface the memory's
        // subject or object concept for the generated query?
        let mut tested_entities = BTreeSet::new();
        for candidate in &candidates {
            // A memory the model wrote no query for stays untested; it comes
            // round again when the cursor wraps.
            let Some(query) = queries
                .queries
                .iter()
                .find(|query| query.id == candidate.id)
                .map(|query| query.query.trim())
                .filter(|query| !query.is_empty())
            else {
                continue;
            };
            let response = self
                .execute_kip_readonly(kip::request_with(
                    format!("SEARCH CONCEPT :query LIMIT {SELF_TEST_SEARCH_LIMIT}"),
                    kip::param("query", query),
                ))
                .await?;
            let observation = assess::search_observation(&response)?;
            let result = assess::single_read_result(&response)?;
            let mut hit_ids = BTreeSet::new();
            assess::collect_entity_objects(result, &mut |id, _| {
                hit_ids.insert(id.to_string());
            });
            let grounded =
                hit_ids.contains(&candidate.subject) || hit_ids.contains(&candidate.object);
            // The question is whether search surfaces the memory among its
            // first hits. A full page without it answers that, however many
            // hits follow; a short page from a search that did not cover the
            // index does not, and leaves the memory untested.
            if !grounded
                && observation.hits.len() < SELF_TEST_SEARCH_LIMIT
                && observation.exhaustive != Some(true)
            {
                continue;
            }
            report.tested += 1;
            tested_entities.insert(candidate.id.clone());
            if grounded {
                report.grounded += 1;
                continue;
            }

            // Ungroundable: enqueue a SleepTask for the next cycle, unless one
            // is already pending for this concept.
            if self.has_pending_review_task(&candidate.subject).await? {
                continue;
            }
            match self
                .run_kip_settlement(self_test_task_request(candidate, query, now_ms))
                .await
            {
                Ok(response) if kip::succeeded(&response) => report.reencode_tasks += 1,
                Ok(response) => {
                    log::warn!(
                        target: "brain",
                        space_id = self.id;
                        "self-test SleepTask creation failed: {}",
                        kip::error_message(&response)
                    );
                }
                Err(err) => {
                    log::warn!(
                        target: "brain",
                        space_id = self.id;
                        "self-test SleepTask creation failed: {err:?}"
                    );
                }
            }
        }

        self.ledger
            .record_self_test(&tested_entities, now_ms)
            .await?;
        self.bump_metrics(|metrics| {
            metrics.self_test_tested += report.tested;
            metrics.self_test_grounded += report.grounded;
            metrics.reencode_tasks += report.reencode_tasks;
        });
        // A pass that tested nothing keeps the last measured groundability.
        if report.tested > 0 {
            self.db
                .set_extension_from("memory_self_test".to_string(), report.clone());
        }
        // Advance past the batch the model was asked about, and only that:
        // candidates cut for the prompt budget were never checked. A probe
        // that could not be judged must not hold the cursor, or every later
        // cycle would pay for the same batch again.
        let next_after = candidates
            .last()
            .map(|c| c.row_id)
            .unwrap_or(cursor.after_id);
        let wrap = reached_end
            && next_after == sampled_after
            && now_ms.saturating_sub(cursor.cycled_at) >= SELF_TEST_RETEST_MS;
        self.db
            .save_extension_from(
                "memory_self_test_cursor".into(),
                &SelfTestCursor {
                    after_id: if wrap { 0 } else { next_after },
                    cycled_at: if wrap { now_ms } else { cursor.cycled_at },
                },
            )
            .await?;
        self.db.flush_metadata().await?;
        Ok(Some(report))
    }

    /// The next `limit` active Propositions after `after_id`, by row id.
    async fn self_test_window(&self, after_id: u64, limit: usize) -> Result<Vec<u64>, BoxError> {
        use anda_db::query::{Filter, RangeQuery};
        let field = |name: &str, value| Box::new(Filter::Field((name.to_string(), value)));
        let space = anda_cognitive_nexus::nexus::DEFAULT_SPACE;
        Ok(self
            .memory
            .nexus()
            .store
            .propositions()
            .query_ids(
                Filter::And(vec![
                    field("_id", RangeQuery::Gt(Fv::U64(after_id))),
                    field("space", RangeQuery::Eq(Fv::Text(space.to_string()))),
                    field("state", RangeQuery::Eq(Fv::Text("active".to_string()))),
                ]),
                Some(limit),
            )
            .await?)
    }

    /// Reads one sampled Proposition with the names a query is written from.
    /// `None` when it has no named active Concept as its subject.
    async fn self_test_candidate(
        &self,
        row_id: u64,
    ) -> Result<Option<SelfTestCandidate>, BoxError> {
        let id = format!("P-{row_id}");
        let row = self
            .self_test_element(anda_kip::ElementKind::Proposition, &id)
            .await?;
        let endpoint = |canonical: &str, stored: &str| match &row[canonical] {
            serde_json::Value::Null => row[stored].clone(),
            value => value.clone(),
        };
        let subject = self
            .self_test_endpoint(endpoint("canonical_subject", "subject"))
            .await?;
        let object = self
            .self_test_endpoint(endpoint("canonical_object", "object"))
            .await?;
        let subject_name = element_field(&subject, "name");
        Ok((!subject_name.is_empty()).then(|| SelfTestCandidate {
            id,
            row_id,
            subject: element_field(&subject, "id"),
            object: element_field(&object, "id"),
            subject_type: assess::local_symbol_name(&element_field(&subject, "schema_ref"))
                .to_string(),
            subject_name,
            object_name: element_label(&object),
        }))
    }

    /// The active Concept an endpoint names, or the literal it holds. A
    /// literal contributes its text and no id: it cannot be what a
    /// `SEARCH CONCEPT` surfaces.
    async fn self_test_endpoint(
        &self,
        endpoint: serde_json::Value,
    ) -> Result<serde_json::Value, BoxError> {
        let Some(id) = endpoint.get("id").and_then(serde_json::Value::as_str) else {
            return Ok(endpoint);
        };
        let row = self
            .self_test_element(anda_kip::ElementKind::Concept, id)
            .await?;
        Ok(if row["_system"]["state"] == "active" {
            row
        } else {
            serde_json::Value::Null
        })
    }

    async fn self_test_element(
        &self,
        kind: anda_kip::ElementKind,
        id: &str,
    ) -> Result<serde_json::Value, BoxError> {
        let pattern = kip::element_id_pattern(kind);
        let response = self
            .execute_kip_readonly(kip::request_with(
                format!("FIND(?e) WHERE {{ {pattern} }} LIMIT 1"),
                kip::param("id", id),
            ))
            .await?;
        Ok(crate::agents::first_row(
            assess::single_read_result(&response)?.clone(),
        ))
    }

    /// True when a pending SleepTask already covers this Concept.
    async fn has_pending_review_task(&self, target: &str) -> Result<bool, BoxError> {
        let response = self
            .execute_kip_readonly(kip::request_with(
                r#"FIND(?task) WHERE {
  ?task CONCEPT {type: "SleepTask"}
  FILTER(?task.attributes.status == "pending")
  ?about CONCEPT {id: :target}
  STRUCTURAL (?task, "about", ?about)
} LIMIT 1"#,
                kip::param("target", target),
            ))
            .await?;
        // An error here means *unknown*, and the caller's fallback is to create
        // one more task than it needed — which the `key` on the upsert then
        // collapses anyway.
        Ok(kip::ok_result(&response).is_some_and(|result| {
            let mut found = false;
            assess::collect_entity_objects(result, &mut |_, _| found = true);
            found
        }))
    }
}

/// Build one bounded request. A single oversized candidate is never sent.
fn self_test_request(
    candidates: &mut Vec<SelfTestCandidate>,
    budget: u64,
) -> Result<anda_core::CompletionRequest, BoxError> {
    let budget = usize::try_from(budget)?;
    let output_tokens = (budget / 4).clamp(1, 4096);
    loop {
        if candidates.is_empty() {
            return Err("self-test candidate does not fit the token budget".into());
        }
        // The output share is reserved here, not sent: some backends reject
        // `max_output_tokens` entirely (as budgeted Recall notes), and the
        // verdicts are short.
        let request = anda_core::CompletionRequest {
            instructions: SELF_TEST_INSTRUCTIONS.into(),
            prompt: serde_json::to_string(candidates)?,
            effort: Some(anda_core::ModelEffort::Low),
            ..Default::default()
        };
        let text = serde_json::json!({"instructions":request.instructions,"prompt":request.prompt,
            "effort":request.effort})
        .to_string();
        if crate::recall_budget::count(&text)? + output_tokens <= budget {
            return Ok(request);
        }
        candidates.pop();
    }
}

/// A memory self-tested longer ago than this becomes eligible for re-sampling,
/// so re-encoded memories eventually get their grounding re-verified.
const SELF_TEST_RETEST_MS: u64 = 30 * 24 * 3_600 * 1_000;

/// How many hits a generated query may bury its memory under.
const SELF_TEST_SEARCH_LIMIT: usize = 8;

/// Where the dream self-test's sampling window sits.
///
/// A Proposition row id: ids only grow and a Proposition is immutable, so
/// "the memories formed after the ones I last looked at" is one range of the
/// id index, and several memories of one commit are never skipped together.
#[derive(Debug, Clone, Copy, Default, serde::Deserialize, serde::Serialize)]
struct SelfTestCursor {
    /// The highest Proposition row id a previous pass already sampled.
    #[serde(default)]
    after_id: u64,
    /// When the cursor last wrapped back to the start of the graph.
    cycled_at: u64,
}

/// One memory sampled for the dream self-test (plan M7); serialized as the
/// query-generation prompt.
#[derive(Debug, serde::Serialize)]
struct SelfTestCandidate {
    id: String,
    #[serde(skip)]
    row_id: u64,
    subject: String,
    object: String,
    subject_type: String,
    subject_name: String,
    object_name: String,
}

/// Reads one string field out of a rendered element, or `""`.
fn element_field(value: &serde_json::Value, field: &str) -> String {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// How a Proposition endpoint reads in a prompt: a Concept's name, or the
/// literal itself when the endpoint is one.
fn element_label(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Object(_) => element_field(value, "name"),
        other if other.is_null() => String::new(),
        other => other.to_string(),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct SelfTestQueries {
    #[serde(default)]
    queries: Vec<SelfTestQuery>,
}

#[derive(Debug, serde::Deserialize)]
struct SelfTestQuery {
    id: String,
    query: String,
}

const SELF_TEST_INSTRUCTIONS: &str = r#"You test the searchability of an AI's memory graph. You will receive a JSON array of memories, each a proposition with a subject, predicate, and object.

For each memory, write ONE short natural-language query a real user would plausibly ask that this memory should answer. Use the everyday words of the subject/object names — never internal ids, never the predicate name verbatim unless a user would say it.

Respond with ONLY a JSON object:
{"queries": [{"id": "<memory id>", "query": "..."}]}"#;

/// Self-test write: enqueue a SleepTask for a memory that search could not
/// surface, pointed at its subject Concept — re-encoding (aliases, a richer
/// description, links to neighbouring memory) happens at the Concept level.
///
/// The task is keyed by the Concept it is about, so a memory that stays
/// ungroundable across several passes accumulates one task rather than one per
/// pass, and `UPSERT` refreshes the existing one instead of colliding with it.
/// `assigned_to` is deliberately absent: KIP 1.x assigned these to a `$system`
/// Person, and the Profile is explicit that semantic assignment — to `$system`
/// least of all — grants no Principal any permission.
fn self_test_task_request(candidate: &SelfTestCandidate, query: &str, now_ms: u64) -> Request {
    let summary = format!(
        "memory self-test: the query {query:?} did not surface `{}` ({}) via search; re-encode the \
         Concept with aliases, a richer description, or links to neighbouring memory so it becomes \
         findable",
        candidate.subject_name, candidate.id
    );
    let parameters = serde_json::Map::from_iter([
        (
            "key".to_string(),
            serde_json::Value::from(format!("self_test:{}", candidate.subject)),
        ),
        (
            "name".to_string(),
            serde_json::Value::from(format!("Re-encode {}", candidate.subject_name)),
        ),
        ("summary".to_string(), serde_json::Value::from(summary)),
        (
            "created_at".to_string(),
            serde_json::Value::from(kip::timestamp(now_ms)),
        ),
        (
            "target".to_string(),
            serde_json::Value::from(candidate.subject.clone()),
        ),
    ]);
    kip::request_with(
        r#"UPSERT CONCEPT ?task {
  MATCH { type: "SleepTask", key: :key }
  SET FIELDS { name: :name }
  SET ATTRIBUTES {
    task_class: "consolidate",
    summary: :summary,
    status: "pending",
    priority: 2,
    created_at: :created_at
  }
  SET STRUCTURAL { ("about", :target) }
}"#,
        parameters,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, name: String) -> SelfTestCandidate {
        SelfTestCandidate {
            id: id.into(),
            row_id: 1,
            subject: "C-1".into(),
            object: "C-2".into(),
            subject_type: "Person".into(),
            subject_name: name,
            object_name: "tea".into(),
        }
    }

    #[test]
    fn self_test_request_counts_sent_text_and_reserves_output() {
        let mut candidates = vec![
            candidate("P-1", "Ada".into()),
            candidate("P-2", "中文内容 ".repeat(5000)),
        ];
        let request = self_test_request(&mut candidates, 1000).unwrap();
        assert_eq!(candidates.len(), 1);
        // Reserved from the budget, never sent to the provider.
        assert_eq!(request.max_output_tokens, None);
        let text = serde_json::json!({"instructions":request.instructions,"prompt":request.prompt,
            "effort":request.effort})
        .to_string();
        assert!(crate::recall_budget::count(&text).unwrap() + 250 <= 1000);
        assert_eq!(
            serde_json::from_str::<Vec<serde_json::Value>>(&request.prompt)
                .unwrap()
                .len(),
            1
        );
        let mut oversized = vec![candidate("P-2", "中文内容 ".repeat(5000))];
        assert!(self_test_request(&mut oversized, 1000).is_err());
    }
}
