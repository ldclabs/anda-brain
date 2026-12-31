//! Agent completion accounting and sequential writer handoff.
use super::*;

pub(super) struct Hooks {
    db: Arc<AndaDB>,
    space: OnceLock<Weak<Space>>,
}

impl Hooks {
    pub(super) fn new(db: Arc<AndaDB>) -> Self {
        Self {
            db,
            space: OnceLock::new(),
        }
    }

    pub(super) fn bind_space(&self, space: Weak<Space>) {
        let _ = self.space.set(space);
    }

    pub(super) fn space(&self) -> Option<Arc<Space>> {
        self.space.get().and_then(Weak::upgrade)
    }
}

/// Formations a scope waits after a cycle that did not complete.
const MAINTENANCE_RETRY_AFTER: u64 = 21;

/// The deepest maintenance scope due at a Formation watermark.
///
/// Only a completed cycle moves a scope's processed marker, so a scope whose
/// cycle keeps failing stays due. Retried after every formation it would spend
/// a whole model cycle each time and keep the cheaper scopes from running;
/// it waits [`MAINTENANCE_RETRY_AFTER`] formations instead, and the next due
/// scope takes the slot meanwhile.
fn due_scope(
    formation_id: DocumentId,
    at: &crate::types::MaintenanceAt,
    attempted: impl Fn(MaintenanceScope) -> DocumentId,
) -> Option<MaintenanceScope> {
    let quick = at.quick.max(at.full);
    [
        (MaintenanceScope::Full, at.full, 168),
        (MaintenanceScope::Quick, quick, 42),
        (MaintenanceScope::Daydream, at.daydream.max(quick), 21),
    ]
    .into_iter()
    .find(|(scope, processed, every)| {
        let attempted = attempted(*scope);
        formation_id >= processed + every
            && (attempted <= *processed || formation_id >= attempted + MAINTENANCE_RETRY_AFTER)
    })
    .map(|(scope, ..)| scope)
}

/// [`due_scope`] at the cadence of an `AutoSleepConfig`, with the same backoff
/// after a cycle that did not complete.
pub(super) fn due_scope_for(
    formation_id: DocumentId,
    at: &crate::types::MaintenanceAt,
    auto_sleep: &AutoSleepConfig,
    attempted: impl Fn(MaintenanceScope) -> DocumentId,
) -> Option<MaintenanceScope> {
    if let Some(every_quick) = auto_sleep.formations_threshold.filter(|&n| n > 0) {
        let full_every = every_quick.saturating_mul(3).clamp(every_quick, 168);
        let retry_after = every_quick.max(1);
        let maintained = at.full.max(at.quick).max(at.daydream);
        return [
            (MaintenanceScope::Full, at.full, full_every),
            (MaintenanceScope::Quick, maintained, every_quick),
        ]
        .into_iter()
        .find(|(scope, processed, every)| {
            let att = attempted(*scope);
            formation_id >= processed + every
                && (att <= *processed || formation_id >= att + retry_after)
        })
        .map(|(scope, ..)| scope);
    }
    due_scope(formation_id, at, attempted)
}

// grcov-excl-start: async_trait rewrites this impl into generated futures; behavior is covered by hook and agent scheduling tests.
#[async_trait::async_trait]
impl BrainHook for Hooks {
    fn is_maintenance_processing(&self) -> bool {
        self.space()
            .map(|space| space.maintenance.is_processing())
            .unwrap_or(false)
    }

    async fn memory_predecessor_failed(
        &self,
        intent: &crate::memory_interface::MemoryIntent,
    ) -> Option<String> {
        let space = self.space()?;
        space.memory_predecessors_failed(intent).await
    }

    async fn on_conversation_end(&self, agent_name: &str, conversation: &Conversation) {
        #[cfg(feature = "experiments")]
        if self.space().is_some_and(|space| !space.automatic) {
            use experiments::{CostStage, StageCost};
            let stage = match agent_name {
                "formation_memory" => Some(CostStage::Formation),
                "recall_memory" => Some(CostStage::Recall),
                "maintenance_memory" => Some(CostStage::Maintenance),
                _ => None,
            };
            if let Some(stage) = stage {
                // Each callback is one execution, including a failed attempt
                // before Formation's retry. Do not overwrite it with final usage.
                let known = conversation.usage.requests > 0
                    || conversation.usage.input_tokens > 0
                    || conversation.usage.output_tokens > 0;
                let mut truncated = false;
                self.db
                    .set_extension_from_with("experiment_costs".into(), |value| {
                        let mut rows: Vec<StageCost> = value.unwrap_or_default();
                        if rows.len() >= 10_000 {
                            truncated = true;
                            return Some(rows);
                        }
                        rows.push(StageCost {
                            stage,
                            conversation: Some(conversation._id),
                            failed: conversation.status != ConversationStatus::Completed,
                            requests: known.then_some(conversation.usage.requests),
                            input_tokens: known.then_some(conversation.usage.input_tokens),
                            output_tokens: known.then_some(conversation.usage.output_tokens),
                            elapsed_ms: None,
                            accounting_complete: false,
                        });
                        Some(rows)
                    });
                if truncated {
                    self.db
                        .set_extension_from("experiment_costs_truncated".into(), true);
                }
            }
        }
        match agent_name {
            "recall_memory" => {
                Space::accumulate_usage(&self.db, "recall_usage", &conversation.usage);
                // Usage ledger (plan M1): count which memories this completed
                // recall surfaced. Counted in memory and visible at once; the
                // periodic flush writes it.
                if conversation.status == ConversationStatus::Completed
                    && let Some(space) = self.space()
                {
                    space.record_recall_usage(&conversation.messages);
                }
            }
            "maintenance_memory" => {
                Space::accumulate_usage(&self.db, "maintenance_usage", &conversation.usage);
                // A completed model call does not attest a consumed change page.
                // Per-Watch progress is retained by Nexus in WatchState.
                // Dream self-test (plan M7): after the sleep cycle ends, probe
                // whether recent memories are actually findable; failures
                // become review SleepTasks for the next cycle.
                if conversation.status == ConversationStatus::Completed
                    && let Some(space) = self.space()
                {
                    // Maintenance re-encodes and merges graph memory, so a
                    // probe miss cached before the cycle could now be
                    // answerable (plan M5 invalidation).
                    space.miss_cache.clear();
                    if space.automatic && !space.engine.is_cancelled() {
                        space.kick_memory_self_test();
                    }
                }
            }
            "formation_memory" => {
                Space::accumulate_usage(&self.db, "formation_usage", &conversation.usage);
                // A Memory Interface receipt settles as soon as its pass
                // ends, so a misrecording is repaired without waiting for a
                // reader (MI §5).
                if matches!(
                    conversation.status,
                    ConversationStatus::Completed | ConversationStatus::Cancelled
                ) && let Some(space) = self.space()
                    && let Err(err) = space.settle_memory_conversation(conversation).await
                {
                    log::warn!(
                        target: "brain",
                        space_id = space.id;
                        "memory receipt settlement failed: {err}"
                    );
                }
                // New memory can answer any past miss: drop the whole
                // negative-knowledge cache (plan M5 invalidation).
                if conversation.status == ConversationStatus::Completed
                    && let Some(space) = self.space()
                {
                    space
                        .last_formation_at_ms
                        .store(space.clock.now_ms(), Ordering::Release);
                    space.miss_cache.clear();
                }
            }
            _ => {}
        }
        if let Some(space) = self.space() {
            space.processing_notify.notify_waiters();
        }
    }

    async fn try_start_formation(&self) {
        let space = match self.space() {
            Some(space) => space,
            None => return,
        };

        if space.engine.is_cancelled() {
            return;
        }
        // A missing marker means nothing was processed yet; resume from the
        // beginning so conversations queued during maintenance are not stuck.
        let id = space.formation.get_processed().unwrap_or_default();
        if let Err(err) = space.restart_formation(SELF_USER_ID, id + 1).await {
            let reason = err.to_string();
            // "No pending ..." simply means no backlog. Anything else is a
            // transient handoff race; no retry — eviction-reload autostart or
            // the next ingest self-heals the queued backlog.
            if !reason.contains("No pending formation conversation") {
                log::warn!(
                    target: "brain",
                    space_id = space.id;
                    "formation resume failed: {reason}"
                );
            }
        }
        // Post-sleep digest: fold freshly committed wiki knowledge into the
        // graph while formation is quiet (PRD §7.3, Daydream cadence).
        #[cfg(feature = "wiki")]
        {
            if space.automatic {
                space.kick_wiki_digest();
                space.kick_wiki_housekeeping(true);
            }
        }
    }

    async fn try_start_maintenance(&self, formation_id: DocumentId) -> Option<DocumentId> {
        let space = match self.space() {
            Some(space) => space,
            None => return None,
        };

        if !space.automatic || space.engine.is_cancelled() {
            return None;
        }
        let scope = due_scope_for(
            formation_id,
            &space.maintenance.get_processed_at(),
            &space.auto_sleep,
            |scope| space.maintenance.get_attempted_at(scope),
        )?;

        let input = MaintenanceInput {
            trigger: "scheduled".to_string(),
            scope,
            timestamp: Some(rfc3339_datetime_now()),
            parameters: None,
            formation_id,
            // Filled by `Space::maintenance` once the settlement has run.
            assessment: None,
        };
        let handoff = (space.formation.processing_id() != 0).then_some(formation_id);
        let claim = space.maintenance.try_claim_after_formation(handoff)?;
        match space.maintenance_claimed(SELF_USER_ID, input, claim).await {
            Ok(rt) => rt.conversation,
            Err(err) => {
                log::error!(target: "brain", formation_id; "scheduled maintenance failed to start: {}", err);
                None
            }
        }
    }
}
// grcov-excl-stop

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MaintenanceAt;

    #[test]
    fn a_failed_scope_backs_off_without_blocking_cheaper_scopes() {
        let at = MaintenanceAt::default();
        let never = |_| 0;
        assert_eq!(due_scope(20, &at, never), None);
        assert_eq!(due_scope(21, &at, never), Some(MaintenanceScope::Daydream));
        assert_eq!(due_scope(42, &at, never), Some(MaintenanceScope::Quick));
        assert_eq!(due_scope(168, &at, never), Some(MaintenanceScope::Full));

        // Full started at 168 and failed: Quick takes the slot, then nothing
        // is due until Full has waited its turn.
        let full_failed = |scope| match scope {
            MaintenanceScope::Full => 168,
            _ => 0,
        };
        let quick_due = MaintenanceAt {
            quick: 126,
            daydream: 147,
            ..at.clone()
        };
        assert_eq!(
            due_scope(169, &quick_due, full_failed),
            Some(MaintenanceScope::Quick)
        );
        let settled = MaintenanceAt {
            quick: 169,
            ..quick_due
        };
        assert_eq!(due_scope(188, &settled, full_failed), None);
        assert_eq!(
            due_scope(189, &settled, full_failed),
            Some(MaintenanceScope::Full)
        );

        // A completed cycle leaves no backoff behind.
        let done = MaintenanceAt {
            full: 168,
            ..settled
        };
        assert_eq!(
            due_scope(211, &done, full_failed),
            Some(MaintenanceScope::Quick)
        );
    }

    #[test]
    fn auto_sleep_formations_threshold_schedules_quick_and_full_with_backoff() {
        let cfg = AutoSleepConfig {
            formations_threshold: Some(8),
            idle_window: None,
            tick_interval: Duration::from_secs(15),
        };
        let at = MaintenanceAt {
            full: 1,
            quick: 0,
            daydream: 0,
            start_at: 1000,
        };
        let never = |_| 0;
        assert_eq!(due_scope_for(8, &at, &cfg, never), None);
        assert_eq!(
            due_scope_for(9, &at, &cfg, never),
            Some(MaintenanceScope::Quick)
        );
        assert_eq!(
            due_scope_for(25, &at, &cfg, never),
            Some(MaintenanceScope::Full)
        );

        // Failed Quick at 9 backs off until 9 + 8 = 17.
        let quick_failed = |scope| match scope {
            MaintenanceScope::Quick => 9,
            _ => 0,
        };
        assert_eq!(due_scope_for(16, &at, &cfg, quick_failed), None);
        assert_eq!(
            due_scope_for(17, &at, &cfg, quick_failed),
            Some(MaintenanceScope::Quick)
        );
    }
}
