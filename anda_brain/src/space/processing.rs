use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingKind {
    Formation,
    Maintenance,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProcessingReport {
    pub kind: ProcessingKind,
    pub conversation: u64,
    pub state: ProcessingState,
    pub failed_reason: Option<String>,
    /// Persisted provider usage; a failed provider call may report no usage.
    pub usage: Usage,
}

impl ProcessingReport {
    pub fn is_terminal(&self) -> bool {
        !matches!(
            self.state,
            ProcessingState::Queued | ProcessingState::Running
        )
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProcessingWait {
    pub timed_out: bool,
    pub report: ProcessingReport,
}

impl Space {
    /// Reads the *requested conversation*, never a high-water mark. Failed
    /// formation remains running while its automatic retry is still owned.
    pub async fn processing_report(
        &self,
        kind: ProcessingKind,
        id: u64,
    ) -> Result<ProcessingReport, BoxError> {
        let (conversation, active) = match kind {
            ProcessingKind::Formation => (
                self.memory.get_conversation(id).await?,
                self.formation.processing_id() == id,
            ),
            ProcessingKind::Maintenance => (
                self.maintenance.conversations.get_conversation(id).await?,
                self.maintenance.processing_id() == id,
            ),
        };
        let state = if active {
            ProcessingState::Running
        } else {
            match conversation.status {
                ConversationStatus::Completed => ProcessingState::Completed,
                ConversationStatus::Failed => ProcessingState::Failed,
                ConversationStatus::Cancelled => ProcessingState::Cancelled,
                ConversationStatus::Submitted if !self.engine.is_cancelled() => {
                    ProcessingState::Queued
                }
                _ => ProcessingState::Interrupted,
            }
        };
        Ok(ProcessingReport {
            kind,
            conversation: id,
            state,
            failed_reason: conversation.failed_reason,
            usage: conversation.usage,
        })
    }

    /// A real-time wait. Timeout does not cancel, relabel or forget the work.
    /// Completed means the model workflow ended; it does not attest arbitrary
    /// semantic change coverage or a successful downstream business task.
    pub async fn wait_for_processing(
        &self,
        kind: ProcessingKind,
        id: u64,
        wait: Duration,
    ) -> Result<ProcessingWait, BoxError> {
        let start = tokio::time::Instant::now();
        loop {
            // Register the notification listener before checking state so a
            // completion racing this check never loses its wakeup.
            let notified = self.processing_notify.notified();
            let remaining = wait.saturating_sub(start.elapsed());
            // While a worker owns the conversation its state is Running, so a
            // wait does not re-read a transcript that grows with every turn.
            // The worker lets go shortly after its last notification, which is
            // why the poll stays short.
            let active = match kind {
                ProcessingKind::Formation => self.formation.processing_id() == id,
                ProcessingKind::Maintenance => self.maintenance.processing_id() == id,
            };
            if !active || remaining.is_zero() {
                let report = self.processing_report(kind, id).await?;
                if report.is_terminal() || remaining.is_zero() {
                    return Ok(ProcessingWait {
                        timed_out: !report.is_terminal(),
                        report,
                    });
                }
            }
            let _ = tokio::time::timeout(Duration::from_millis(200).min(remaining), notified).await;
        }
    }
}
