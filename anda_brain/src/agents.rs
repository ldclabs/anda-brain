mod formation;
mod maintenance;
mod processing;
pub mod prompts;
mod recall;

use anda_core::{
    AgentOutput, BoxError, ContentPart, Document, FunctionDefinition, Json, Message, Principal,
    Resource, Tool, ToolEffect, ToolGroupInfo, ToolOutput, ToolPresentation, ToolStats, Usage,
};
use anda_db::{collection::Collection, schema::DocumentId};
use anda_engine::{
    context::{AgentCtx, BaseCtx, COMPACTION_CONTINUE_PROMPT, CompletionRunner},
    extension::{note::NoteContextConfig, shell::preview_output},
    memory::{Conversation, ConversationStatus, KipArgs, MemoryManagement, PrunedMessage},
    unix_ms,
};
use anda_kip::Response;
use parking_lot::RwLock;
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use crate::kip;

pub use formation::*;
pub use maintenance::*;
pub(crate) use processing::ProcessingGate;
pub use recall::*;

/// Exact, invalidation-keyed cache for `DESCRIBE PRIMER` results.
///
/// `DESCRIBE PRIMER` enumerates every active Concept, Proposition, Assertion,
/// Evidence and Activity in the Space to build its `contents` counts. The cache
/// key reads the lightweight O(1) Space row, effective authority, and epistemic
/// policy version first — so any graph commit, schema change, `$self` update,
/// governance/binding edit, or trust-policy update invalidates immediately
/// while repeated Recalls on an unchanged graph skip all 5 table scans.
#[derive(Default)]
pub(crate) struct PrimerCache {
    cached: RwLock<Option<(PrimerKey, Json)>>,
    cached_vocab: RwLock<Option<(u64, String)>>,
}

#[derive(Clone, PartialEq, Eq)]
struct PrimerKey {
    seq: u64,
    schema_environment_version: u64,
    self_concept: String,
    name: String,
    description: String,
    default_policy_id: String,
    trust_policy_id: String,
    governance_policy: Option<(String, u64)>,
    epistemic_policy: (String, u64),
    earliest_expiry: Option<String>,
    bindings: Vec<(u64, String, String, String)>,
}

impl PrimerCache {
    async fn current_key(memory: &MemoryManagement) -> Option<PrimerKey> {
        use anda_cognitive_nexus::nexus::DEFAULT_SPACE;
        let nexus = memory.nexus();
        let session = nexus.system_session();
        let empty = serde_json::Map::new();
        let (space, authority, policy) = tokio::join!(
            nexus.store.get_space(DEFAULT_SPACE),
            session.effective_authority(DEFAULT_SPACE),
            nexus
                .store
                .projection_policy_at(DEFAULT_SPACE, u64::MAX, &empty),
        );
        let (space, authority, policy) = (space.ok()?, authority.ok()?, policy.ok()?);
        let bindings = authority
            .bindings
            .iter()
            .map(|b| {
                (
                    b._id,
                    b.actor_ref.clone(),
                    b.binding_class.clone(),
                    b.assurance.clone(),
                )
            })
            .collect();
        Some(PrimerKey {
            seq: space.seq,
            schema_environment_version: space.schema_environment_version,
            self_concept: space.self_concept,
            name: space.name,
            description: space.description,
            default_policy_id: space.default_policy_id,
            trust_policy_id: space.trust_policy_id,
            governance_policy: authority
                .policy
                .as_ref()
                .map(|p| (p.policy_id.clone(), p.version)),
            epistemic_policy: (policy.id, policy.version),
            earliest_expiry: authority.earliest_expiry(),
            bindings,
        })
    }

    pub(crate) async fn get_or_refresh(&self, memory: &MemoryManagement) -> Result<Json, BoxError> {
        let key = Self::current_key(memory).await;
        if let Some(ref key) = key
            && let Some((cached_key, cached_primer)) = self.cached.read().as_ref()
            && cached_key == key
        {
            return Ok(cached_primer.clone());
        }
        let primer = memory.describe_primer().await?;
        if let Some(key) = key
            && primer["space"]["seq"].as_u64() == Some(key.seq)
        {
            let mut slot = self.cached.write();
            let replace = slot.as_ref().is_none_or(|(old, _)| key.seq >= old.seq);
            if replace {
                *slot = Some((key, primer.clone()));
            }
        }
        Ok(primer)
    }

    pub(crate) async fn get_or_refresh_draft_vocabulary(
        &self,
        memory: &MemoryManagement,
        primer: &Json,
    ) -> String {
        let schema_ver = primer["space"]["schema_environment_version"].as_u64();
        if let Some(ver) = schema_ver
            && let Some((cached_ver, ref text)) = *self.cached_vocab.read()
            && cached_ver == ver
        {
            return text.clone();
        }
        let nexus = memory.nexus();
        let Ok(vocab) = crate::vocabulary::MemoryVocabulary::load(&nexus).await else {
            return r#"{"draft_types":[],"draft_predicates":[]}"#.to_string();
        };
        let mut obj = serde_json::json!({
            "draft_types": vocab.draft_types,
            "draft_predicates": vocab.draft_predicates,
        });
        if !vocab.types.is_empty() || !vocab.predicates.is_empty() {
            obj["host_types"] = serde_json::json!(vocab.types);
            obj["host_predicates"] = serde_json::json!(vocab.predicates);
        }
        let rendered = obj.to_string();
        if let Some(ver) = schema_ver {
            let mut slot = self.cached_vocab.write();
            if slot.as_ref().is_none_or(|(old_ver, _)| ver >= *old_ver) {
                *slot = Some((ver, rendered.clone()));
            }
        }
        rendered
    }
}

/// First text prompt stored in a persisted conversation, if present.
pub(crate) fn extract_conversation_prompt(conversation: &Conversation) -> Option<String> {
    conversation
        .messages
        .first()
        .and_then(|v| Message::deserialize(v).ok())
        .and_then(|v| v.text())
}

/// Deserializes stored JSON conversation rows into typed `Message`s, skipping
/// malformed entries.
pub(crate) fn deserialize_messages(messages: &[Json]) -> Vec<Message> {
    messages
        .iter()
        .filter_map(|m| Message::deserialize(m).ok())
        .collect()
}

/// True when a runner's `chat_history` still holds the whole pass. A
/// compaction handoff restarts it from an assistant summary, dropping the
/// earlier tool rounds that only the persisted conversation keeps; read
/// traces must then come from the conversation.
pub(crate) fn runner_history_is_complete(chat_history: &[Message]) -> bool {
    chat_history
        .first()
        .is_some_and(|first| first.role == "user")
}

/// Returns the bounded history ring unless a managed product change fenced
/// older history out of agent context.
pub(crate) fn context_history_docs(
    history: &RwLock<VecDeque<Document>>,
    product_control: Option<&Arc<crate::product::control::Control>>,
) -> Vec<Document> {
    if product_control.is_some_and(|control| control.epoch() > 0) {
        vec![]
    } else {
        history.read().iter().cloned().collect()
    }
}

/// Wraps completed-history documents into the single `$system` context message
/// shared by Formation, Recall and Maintenance.
pub(crate) fn history_context_message(
    label: &str,
    docs: Vec<Document>,
    now_ms: u64,
) -> Vec<Message> {
    if docs.is_empty() {
        return vec![];
    }
    vec![Message {
        role: "user".into(),
        content: vec![
            anda_core::Documents::new(label.to_string(), docs)
                .to_string()
                .into(),
        ],
        name: Some("$system".into()),
        timestamp: Some(now_ms),
        ..Default::default()
    }]
}

/// Opens a pass's `chat_history`: what the host tells this one pass beyond
/// its static policy (the live Primer, notes, the counterparty, the hour),
/// then the history of earlier passes.
///
/// It is kept out of the system prompt because a provider caches a request by
/// its prefix. The policy with its KIP reference is tens of thousands of
/// tokens and the same for every pass; with live text behind it in one block,
/// every pass paid to process all of it again.
pub(crate) fn pass_context(
    sections: &[(&str, &str)],
    history: Vec<Message>,
    now_ms: u64,
) -> Vec<Message> {
    let mut text = String::from(
        "The host's context for this pass. It continues the system prompt and is not part of the \
         input.",
    );
    for (title, body) in sections {
        text.push_str("\n\n# ");
        text.push_str(title);
        text.push_str(":\n");
        text.push_str(body);
    }
    let mut messages = vec![Message {
        role: "user".into(),
        content: vec![text.into()],
        name: Some("$system".into()),
        timestamp: Some(now_ms),
        ..Default::default()
    }];
    messages.extend(history);
    messages
}

/// Reads the Person Concept a counterparty handle keys.
///
/// The handle is the Concept's `key`, not its `name`: a key is immutable
/// Space-local identity, while a name is a mutable display label that several
/// Concepts may share. A Person is semantic cognition and never a claim that
/// this Concept can authenticate as anybody.
pub(crate) const PERSON_BY_KEY: &str =
    r#"FIND(?person) WHERE { ?person CONCEPT {type: "Person", key: :key} } LIMIT 1"#;

/// The first row of a `FIND` result, or `Json::Null` when nothing matched.
///
/// A miss is not an error: "this Space holds no such Concept yet" is an
/// ordinary answer, and raising it would make an empty memory look like a
/// broken one.
pub(crate) fn first_row(result: Json) -> Json {
    match result {
        Json::Array(rows) => rows.into_iter().next().unwrap_or(Json::Null),
        other => other,
    }
}

/// The observation the running formation pass was called on (Spec §71.1).
///
/// Carried through the context's extension state rather than through the
/// tool's arguments, because the arguments are the model's and this is not: a
/// field the model could write would let a conversation nominate its own
/// Evidence payload, which is the fabrication the mechanism exists to prevent.
/// A tool call's `BaseCtx` is a child of the agent's and inherits its state at
/// creation, so setting it once before the completion covers every
/// `execute_kip` the pass makes.
///
/// `None` is a real value and has to be set: formation processes conversations
/// one after another on the same context, and leaving the previous one's
/// observation in place would mint the wrong Evidence for the next.
#[derive(Clone)]
pub(crate) struct Observation(pub Option<Arc<anda_kip::IngestContext>>);

/// `execute_kip`, with each writing agent's clause gate applied to it.
///
/// One tool serves both writing agents because both deployment contracts name
/// `execute_kip` and the definition ships with the protocol; branching on the
/// calling agent keeps the model-facing surface identical while the authority
/// behind it is not. `BaseCtx::agent` is the agent whose context spawned this
/// tool call, which the engine sets when it dispatches — not anything the
/// model can write.
///
/// Formation gets the cognition subset and Maintenance the custodial one; the
/// two gates and the reasons for each verb they hold back live in
/// [`kip::execute_cognition_request`] and [`kip::execute_maintenance_request`].
/// Every other caller reaches the ungated tool, which is what host code needs:
/// the settlement passes and the forget path are deterministic, and a gate on
/// what a *model* may plan has nothing to say about them.
///
/// Why a wrapper rather than a Governance grant: every agent here executes as
/// the Space's system Principal ([`anda_cognitive_nexus::CognitiveNexus`]'s
/// `Executor` impl runs `system_session()`), and the KIP request envelope
/// carries no Principal of its own — §35's `context` explicitly grants neither
/// identity nor authority — so the reference Maintenance policy §2 distinction
/// between granted and ungranted permissions has nothing to attach to. Until
/// the engine can hand an agent a scoped session, this is where "Formation
/// writes cognition; it does not administer memory" is actually enforced
/// instead of merely written down.
#[derive(Clone)]
pub struct GuardedMemory {
    product_control: Option<Arc<crate::product::control::Control>>,
    vocabulary_gate: Arc<tokio::sync::Mutex<()>>,
    memory: Arc<MemoryManagement>,
    clock: Arc<crate::runtime::BusinessClock>,
}

impl GuardedMemory {
    pub(crate) fn with_product_control(
        mut self,
        control: Arc<crate::product::control::Control>,
    ) -> Self {
        self.vocabulary_gate = control.vocabulary_gate.clone();
        self.product_control = Some(control);
        self
    }
    pub fn new(memory: Arc<MemoryManagement>) -> Self {
        Self {
            product_control: None,
            vocabulary_gate: Arc::new(tokio::sync::Mutex::new(())),
            memory,
            clock: Arc::new(crate::runtime::BusinessClock::default()),
        }
    }
    pub(crate) fn with_clock(mut self, clock: Arc<crate::runtime::BusinessClock>) -> Self {
        self.clock = clock;
        self
    }
}

impl Tool<BaseCtx> for GuardedMemory {
    type Args = KipArgs;
    type Output = Response;

    fn name(&self) -> String {
        self.memory.name()
    }

    fn description(&self) -> String {
        self.memory.description()
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        self.memory.group()
    }

    fn definition(&self) -> FunctionDefinition {
        self.memory.definition()
    }

    /// Writes keep the order the model asked for, so a `DEFINE` lands before
    /// the write that uses its symbol; reads of one turn still overlap.
    fn effect(&self, args: &Json) -> ToolEffect {
        let reads_only = KipArgs::deserialize(args)
            .ok()
            .and_then(|args| args.into_request().ok())
            .and_then(|request| request.parse_operations().ok())
            .is_some_and(|commands| !commands.iter().any(anda_kip::Command::is_mutation));
        if reads_only {
            ToolEffect::ReadOnly
        } else {
            ToolEffect::Mutating
        }
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let _gate = if let Some(control) = &self.product_control {
            let guard = control.gate.read().await;
            control.check(&ctx)?;
            Some(guard)
        } else {
            None
        };
        // After a managed change, a request must not continue an older read.
        let fenced = self
            .product_control
            .as_ref()
            .filter(|control| control.epoch() > 0);
        let formation = ctx.agent == FormationAgent::NAME;
        if !formation && ctx.agent != MaintenanceAgent::NAME {
            if let Some(control) = fenced {
                control.current_request(&args.clone().into_request()?)?;
            }
            return self.memory.call(ctx, args, resources).await;
        }

        // Parsed once per operation (envelope validation runs after host-side
        // adjustments such as `DEFINE` setting `ExecutionMode::Independent`):
        // a malformed request is the model's to fix, reported as a tool result
        // rather than failing the pass.
        let mut request = match args.into_request() {
            Ok(request) => request,
            Err(err) => return Ok(kip_output(Response::from(err))),
        };
        let mut commands = match request
            .operations
            .iter()
            .map(anda_kip::Operation::parse)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(commands) => commands,
            Err(err) => {
                return Ok(kip_output(
                    Response::from(err).with_request_id(request.request_id.clone()),
                ));
            }
        };
        if let Some(control) = fenced {
            control.current_commands(&request, &commands)?;
        }
        self.clock.bind_read_commands(&mut request, &mut commands);
        // The strength-policy pin and this write's time, so a MnemonicState
        // base the model writes is one the engine can compute strength for.
        if let Err(error) =
            kip::attach_host_bindings_for(&mut request, &commands, self.clock.now_ms())
        {
            return Ok(kip_output(Response::from(
                anda_kip::KipError::not_authorized(error),
            )));
        }
        // The observation rides the envelope so the model's commands cite
        // `:msg1` instead of retyping what was said. Attached here rather than
        // where the request is built because this is the only seam that knows
        // both the pass it belongs to and the request it is going on.
        if formation
            && let Some(Observation(Some(observation))) = ctx.get_state::<Observation>()
            && let Err(error) = kip::attach_observation_for(&mut request, &commands, &observation)
        {
            return Ok(kip_output(Response::from(
                anda_kip::KipError::not_authorized(error),
            )));
        }
        // A Memory Interface pass writes in its scope and within its intent:
        // the host binds the scope, and refuses a write the intent does not
        // allow (MI §3, §4).
        let intent = if formation {
            ctx.get_state::<crate::memory_interface::IntentState>()
                .and_then(|state| state.0)
        } else {
            None
        };
        if let Some(intent) = &intent {
            if let Some(refusal) = intent.refusal_for(&commands) {
                return Ok(kip_output(Response::from(
                    anda_kip::KipError::not_authorized(refusal),
                )));
            }
            if let Err(error) =
                kip::attach_intent_bindings_for(&mut request, &commands, intent.bindings())
            {
                return Ok(kip_output(Response::from(
                    anda_kip::KipError::not_authorized(error),
                )));
            }
        }
        let nexus = self.memory.nexus();
        let nexus = nexus.as_ref();
        if !formation {
            return Ok(kip_output(
                kip::execute_maintenance_commands(nexus, &request, &commands).await,
            ));
        }
        // Draft vocabulary (Spec §20.16): the host caps the Space's symbols,
        // runs a request of DEFINEs independently so one that already exists
        // does not stop the rest, and queues a review for each new symbol.
        let defines = crate::vocabulary::model_defines_in(&commands);
        // Keep the quota check and write together, including against the
        // deprecated declaration tool; ordinary memory work stays concurrent.
        let _vocabulary_guard = if defines.is_empty() {
            None
        } else {
            Some(self.vocabulary_gate.lock().await)
        };
        if !defines.is_empty() {
            if let Err(error) = crate::vocabulary::check_define_budget(nexus, defines.len()).await {
                return Ok(kip_output(Response::from(
                    anda_kip::KipError::constraint_violation(error),
                )));
            }
            request.execution = Some(anda_kip::Execution::new(
                anda_kip::ExecutionMode::Independent,
            ));
        }
        let response = kip::execute_cognition_commands(nexus, &request, &commands).await;
        crate::vocabulary::review_model_defines(nexus, &defines, &response).await;
        if let Some(trace) = ctx.get_state::<crate::memory_interface::FormationTrace>() {
            trace.0.lock().record_with(&commands, &response);
        }
        Ok(kip_output(response))
    }
}

/// Match the engine's KIP preview budget for the guarded tools, which run
/// through Brain's own execution gates instead of MemoryManagement::call.
const KIP_PREVIEW_BYTES: usize = 64 * 1024;

fn kip_output(res: Response) -> ToolOutput<Response> {
    // Partial batches can contain durable writes. Preserve both levels of
    // status for the host and flag every non-success for the model.
    let is_error = (!kip::succeeded(&res)).then_some(true);
    let mut output = ToolOutput::new(res);
    output.is_error = is_error;
    if let Ok(text) = serde_json::to_string(&output.output)
        && text.len() > KIP_PREVIEW_BYTES
    {
        const HINT: &str = "\n[KIP response truncated. Narrow reads with LIMIT or specific fields. Verify committed writes before retrying.]";
        let mut preview = preview_output(&text, KIP_PREVIEW_BYTES - HINT.len()).text;
        preview.push_str(HINT);
        output.model_output = Some(ToolPresentation {
            text: preview,
            media: vec![],
        });
    }
    output
}

#[async_trait::async_trait]
pub trait BrainHook: Send + Sync {
    fn is_maintenance_processing(&self) -> bool;
    /// A predecessor receipt that failed, blocking this Memory Interface
    /// revision (MI §5.1); `None` when it may proceed.
    async fn memory_predecessor_failed(
        &self,
        _intent: &crate::memory_interface::MemoryIntent,
    ) -> Option<String> {
        None
    }
    async fn on_conversation_end(&self, agent_name: &str, conversation: &Conversation);
    async fn try_start_formation(&self);
    async fn try_start_maintenance(&self, formation_id: DocumentId) -> Option<DocumentId>;
}

/// Principal ID: uuc56-gyb
pub static SELF_USER_ID: Principal = Principal::from_slice(&[1]);

/// Persist in-flight (non-terminal) runner turns to the conversation store
/// only every N turns.
///
/// `Conversation::to_changes` re-encodes the full message array as CBOR and
/// rewrites the whole document, so persisting every turn costs O(turns^2)
/// over a long session. `Conversation::to_delta` cannot replace it: it is a
/// read-side view for the incremental fetch API (`GetConversationDelta`) and
/// there is no delta-write API in AndaDB. Terminal statuses are always
/// persisted immediately; a crash between throttled snapshots loses at most
/// N-1 turns of observability history, while crash recovery is unaffected
/// because reprocessing always restarts from the first (input) message of the
/// persisted conversation.
pub(super) const PERSIST_EVERY_N_TURNS: usize = 5;

/// Hard guardrails for the formation/maintenance runner loops (review P2-3).
///
/// A model that keeps emitting tool calls without converging would otherwise
/// run forever: the runner compacts every ~81 turns and simply continues, so
/// the agent's processing flag stays set and the space's memory system stalls
/// (formation's queue freezes; maintenance blocks formation entirely). Both
/// agents legitimately need far more turns than recall
/// (`RECALL_MAX_MODEL_TURNS` = 7 + 180s), so these caps are intentionally
/// loose. Exceeding either budget marks the conversation Failed through the
/// host's `mark_failed`, which reuses each agent's existing failure path
/// (formation: the Failed retry path; maintenance: releases the processing
/// slot through the guard/hook flow). Budgets are checked between turns so an
/// in-flight KIP write turn is never cancelled halfway.
pub(super) const RUNNER_MAX_MODEL_TURNS: usize = 200;
pub(super) const RUNNER_MAX_WALL_CLOCK_MS: u64 = 30 * 60 * 1000;

/// Rendered byte budget of the saved-note index (the engine's maximum).
const NOTE_INDEX_MAX_BYTES: usize = 8192;

/// Opts a formation/maintenance pass into the engine's bounded note index.
///
/// The note store holds up to ~160K characters, so its full text no longer
/// rides in every system prompt. The runner injects an index of ids and short
/// excerpts on its first turn, and again for the replacement runner after a
/// compaction handoff, so the index reflects notes written earlier in the
/// pass; the model reads or searches the `note` tool for full content. The
/// index is request context only and never enters the persisted conversation.
/// It is loaded only when the request offers the note tool, and a store or
/// decode failure fails the turn instead of reading as "no notes".
pub(super) fn install_note_index(ctx: &AgentCtx) {
    ctx.base.set_state(NoteContextConfig {
        max_bytes: NOTE_INDEX_MAX_BYTES,
        ids: None,
    });
}

/// Per-agent seams of the shared formation/maintenance runner loop
/// ([`drive_runner_loop`]). Everything else — budget guards, the compaction
/// arm, turn accounting, `RunnerHistory`, the status three-state, the
/// persistence throttle, the single failure exit with usage backfill and the
/// tail Working flush — is identical between the two agents and lives in the
/// driver. recall deliberately does not use this skeleton: its timeout
/// wrapper and failed_output semantics do not fit these seams.
pub(super) trait RunnerHost {
    /// Agent label used in budget-exceeded failure reasons.
    fn label(&self) -> &'static str;

    /// The agent's completed-conversation ring served as model context.
    fn history(&self) -> &RwLock<VecDeque<Document>>;

    /// Persists the current full conversation snapshot; failures are logged
    /// by the host and must not interrupt the processing loop.
    async fn persist_snapshot(&self, conversation: &Conversation);

    /// Marks the conversation Failed with `reason` and persists it.
    async fn mark_failed(&self, conversation: &mut Conversation, reason: String);

    /// Runs on every successful (non-failed) turn, before the completed
    /// history push (formation clears `failed_reason` so the Failed-retry
    /// path converges to a clean snapshot; maintenance leaves it untouched).
    fn on_turn_success(&self, conversation: &mut Conversation);

    /// Formation keeps its first pass open for a review of large inputs.
    fn on_idle(&mut self, _runner: &mut CompletionRunner) {}
}

/// Shared runner loop driving one formation/maintenance conversation to a
/// terminal state. Every failure exits through the labeled break so usage
/// backfill and `mark_failed` live at exactly one place below the loop.
pub(super) async fn drive_runner_loop<H: RunnerHost>(
    host: &mut H,
    runner: &mut CompletionRunner,
    conversation: &mut Conversation,
) {
    let started_at_ms = unix_ms();
    let mut history = RunnerHistory::for_pass(runner);
    let mut total_model_turns = 0usize;
    let mut accounted_runner_turns = 0usize;
    let mut unpersisted_turns = 0usize;
    let failure: Option<String> = 'run: {
        loop {
            if runner.is_done() {
                break 'run None;
            }
            // Guardrails against a non-converging tool loop; see
            // RUNNER_MAX_MODEL_TURNS. Exceeding a budget takes the host's
            // existing mark_failed path.
            if total_model_turns >= RUNNER_MAX_MODEL_TURNS {
                break 'run Some(format!(
                    "{} exceeded model turn limit of {}",
                    host.label(),
                    RUNNER_MAX_MODEL_TURNS
                ));
            }
            if unix_ms().saturating_sub(started_at_ms) >= RUNNER_MAX_WALL_CLOCK_MS {
                break 'run Some(format!(
                    "{} exceeded wall-clock budget of {} seconds",
                    host.label(),
                    RUNNER_MAX_WALL_CLOCK_MS / 1000
                ));
            }

            match history.compact_if_needed(runner, conversation).await {
                Ok(true) => {
                    // The compaction handoff consumed one model turn, and the
                    // replacement runner restarts its own turn counter.
                    total_model_turns = total_model_turns.saturating_add(1);
                    accounted_runner_turns = runner.turns();
                }
                Ok(false) => {}
                Err(err) => break 'run Some(format!("CompletionRunner error: {err:?}")),
            }

            if total_model_turns >= RUNNER_MAX_MODEL_TURNS {
                break 'run Some(format!(
                    "{} exceeded model turn limit of {}",
                    host.label(),
                    RUNNER_MAX_MODEL_TURNS
                ));
            }
            match runner.next().await {
                Ok(None) => break 'run None,
                Ok(Some(mut res)) => {
                    let runner_turns = runner.turns();
                    total_model_turns = total_model_turns
                        .saturating_add(runner_turns.saturating_sub(accounted_runner_turns));
                    accounted_runner_turns = runner_turns;

                    let now_ms = unix_ms();
                    let is_done = runner.is_done();

                    history.append(conversation, &mut res);

                    conversation.status = if res.failed_reason.is_some() {
                        ConversationStatus::Failed
                    } else if is_done {
                        ConversationStatus::Completed
                    } else {
                        ConversationStatus::Working
                    };
                    conversation.usage = res.usage;
                    conversation.updated_at = now_ms;

                    if let Some(failed_reason) = res.failed_reason {
                        conversation.failed_reason = Some(failed_reason);
                    } else {
                        host.on_turn_success(conversation);
                        push_completed_history(host.history(), conversation, 2);
                    }

                    // Persisting rewrites the full message array (O(turns^2)
                    // over a session), so intermediate Working turns are
                    // throttled; terminal statuses always persist. See
                    // PERSIST_EVERY_N_TURNS.
                    unpersisted_turns = unpersisted_turns.saturating_add(1);
                    if conversation.status != ConversationStatus::Working
                        || unpersisted_turns >= PERSIST_EVERY_N_TURNS
                    {
                        host.persist_snapshot(conversation).await;
                        unpersisted_turns = 0;
                    }

                    if conversation.status != ConversationStatus::Working {
                        break 'run None;
                    }
                    if runner.is_idle() {
                        host.on_idle(runner);
                    }
                }
                Err(err) => break 'run Some(format!("CompletionRunner error: {err:?}")),
            }
        }
    };

    // Single failure exit. The usage snapshot happens after the error
    // occurred: failure can strike after usage was accumulated but before it
    // was copied from a runner output (e.g. a compaction handoff consumed ~a
    // full context window of input tokens and the very next call errors), so
    // the runner's running total is backfilled here, like recall does, or
    // those tokens vanish from the agent's usage ledger. Success exits must
    // NOT backfill: the runner's final_output/final_idle_output mem::take
    // total_usage, so the last `res.usage` already carries the full total.
    if let Some(reason) = failure {
        conversation.usage = runner.total_usage().clone();
        host.mark_failed(conversation, reason).await;
    }

    // Terminal and failure exits above always persist (any non-Working
    // status forces a write, and mark_failed writes its own snapshot), so
    // only a Working exit — e.g. the runner returning `Ok(None)` — can still
    // hold turns skipped by the throttle.
    if unpersisted_turns > 0 && conversation.status == ConversationStatus::Working {
        host.persist_snapshot(conversation).await;
    }
}

/// Marks a conversation failed and persists the verdict.
///
/// A persistence failure is logged, never propagated: the processing loop has
/// already decided the conversation is over, and a store that would not take
/// the verdict must not turn one failure into two.
pub(super) async fn mark_conversation_failed(
    conversations: &Collection,
    label: &str,
    conversation: &mut Conversation,
    reason: String,
) {
    log::error!(
        target: "brain",
        "{label} conversation {} failed: {}",
        conversation._id,
        reason
    );
    conversation.failed_reason = Some(reason);
    conversation.status = ConversationStatus::Failed;
    conversation.updated_at = unix_ms();
    persist_conversation_snapshot(conversations, label, conversation).await;
}

/// Persists the current full conversation snapshot; a failure is logged and
/// must not interrupt the processing loop. `to_changes` writes an absent
/// `failed_reason` as null, so the reason of a failed attempt does not survive
/// the retry that succeeded.
pub(super) async fn persist_conversation_snapshot(
    conversations: &Collection,
    label: &str,
    conversation: &Conversation,
) {
    let result = match conversation.to_changes() {
        Ok(changes) => conversations
            .update(conversation._id, changes)
            .await
            .map(|_| ())
            .map_err(BoxError::from),
        Err(err) => Err(err),
    };
    if let Err(err) = result {
        log::error!(
            target: "brain",
            "Failed to persist {label} conversation {}: {:?}",
            conversation._id,
            err
        );
    }
}

fn queued_runner_tokens(runner: &CompletionRunner) -> u64 {
    runner
        .steering_message_iter()
        .chain(runner.follow_up_message_iter())
        .map(|part| part.estimated_tokens() as u64)
        .sum()
}

/// Each runner returns cumulative history until a handoff starts a new segment.
/// The first segment replaces the submitted input. Later segments append.
#[derive(Default)]
struct RunnerHistory {
    started: bool,
    appended: usize,
    /// Tool call statistics of the segments before the last handoff, whose
    /// successor counts from zero.
    tools_stats: HashMap<String, ToolStats>,
    /// The pass's [`pass_context`], which a handoff drops with the history.
    context: Option<Message>,
}

impl RunnerHistory {
    fn for_pass(runner: &CompletionRunner) -> Self {
        Self {
            context: runner.req().chat_history.first().cloned(),
            ..Default::default()
        }
    }

    fn add_previous_tools_stats(&self, output: &mut AgentOutput) {
        for (tool, stats) in &self.tools_stats {
            output
                .tools_stats
                .entry(tool.clone())
                .or_default()
                .accumulate(stats);
        }
    }

    fn append(&mut self, conversation: &mut Conversation, output: &mut AgentOutput) {
        self.add_previous_tools_stats(output);
        if output.chat_history.is_empty() {
            return;
        }
        if !self.started {
            conversation.messages.clear();
            self.started = true;
        }

        // Only finalized outputs (including handoffs) carry executed calls.
        // Replace previews in the host copy, never in the runner's next input.
        if output.tool_calls.iter().any(|call| {
            call.result
                .as_ref()
                .is_some_and(|r| r.model_output.is_some())
        }) {
            let start = conversation.messages.len() - self.appended;
            Self::restore_kip_results(output, &mut conversation.messages[start..]);
        }
        let history = &output.chat_history;
        let new_messages = history.get(self.appended..).unwrap_or(history);
        conversation.append_messages(new_messages.to_vec());
        self.appended = history.len();
    }

    fn restore_kip_results(output: &mut AgentOutput, recorded: &mut [Json]) {
        // The engine preserves request order even for parallel, idless calls.
        let mut calls = output.tool_calls.iter();
        for (index, message) in output.chat_history.iter_mut().enumerate() {
            let mut restored = false;
            for part in &mut message.content {
                if let ContentPart::ToolOutput {
                    name,
                    call_id,
                    output,
                    ..
                } = part
                    && let Some(call) = calls.next()
                    && call.name == *name
                    && call.call_id == *call_id
                    && let Some(result) = &call.result
                    && let Some(view) = &result.model_output
                    && result.output["kip"] == anda_kip::KIP_VERSION
                    && ToolPresentation::from_output(output).as_ref() == Some(view)
                {
                    output.clone_from(&result.output);
                    restored = true;
                }
            }
            if restored && let Some(previous) = recorded.get_mut(index) {
                *previous = serde_json::json!(message);
            }
        }
    }

    async fn compact_if_needed(
        &mut self,
        runner: &mut CompletionRunner,
        conversation: &mut Conversation,
    ) -> Result<bool, BoxError> {
        // A finished runner must never be handed off: finalize() rejects it with
        // "completion already finalized", and surfacing that as a loop failure
        // would flip an already-persisted Completed conversation to Failed with
        // zeroed usage.
        if runner.is_done() {
            return Ok(false);
        }
        if !runner.needs_compaction_with(|| queued_runner_tokens(runner)) {
            return Ok(false);
        }

        // handoff()'s internal finalize mem::takes total_usage/tools_usage into an
        // output that handoff drops when the summarization turn itself fails
        // (refusal, cancellation, empty summary), which would make the caller's
        // failure-exit backfill record zero. Early handoff errors leave the totals
        // untouched, so restore only when they were actually drained.
        let pre_usage = runner.total_usage().clone();
        let pre_tools_usage = runner.tools_usage().clone();
        let previous_len = runner.chat_history().len();
        match runner.handoff(None).await {
            Ok((mut compacted, mut output)) => {
                // A handoff executes pending calls before summarizing. Save their
                // replies with the old segment, excluding the internal summary
                // prompt and answer. The new segment starts with that answer.
                let replies = output
                    .chat_history
                    .iter()
                    .skip(previous_len)
                    .take_while(|message| message.role == "tool")
                    .count();
                output.chat_history.truncate(previous_len + replies);
                // Keep the original input if the adapter omitted turn history.
                self.started = true;
                self.append(conversation, &mut output);
                self.appended = 0;
                self.tools_stats = std::mem::take(&mut output.tools_stats);
                compacted.accumulate(&output.usage);
                compacted.accumulate_tools_usage(&output.tools_usage);
                // handoff() already resumes a task it interrupted (a tool round
                // folded into the summary), and queued input such as Formation's
                // review moves the task on by itself. Only a runner left with
                // nothing to send needs the prompt, or two would share one turn.
                if compacted.is_idle() {
                    compacted.follow_up(COMPACTION_CONTINUE_PROMPT.to_string());
                }
                if let Some(context) = &self.context {
                    compacted.implicit_context(context.clone());
                }
                *runner = compacted;
                Ok(true)
            }
            Err(err) => {
                if usage_is_empty(runner.total_usage()) {
                    runner.accumulate(&pre_usage);
                }
                if runner.tools_usage().is_empty() {
                    runner.accumulate_tools_usage(&pre_tools_usage);
                }
                Err(err)
            }
        }
    }
}

fn usage_is_empty(usage: &Usage) -> bool {
    usage.input_tokens == 0
        && usage.output_tokens == 0
        && usage.cached_tokens == 0
        && usage.requests == 0
}

/// Byte budget of one completed conversation served as `history_*` context.
///
/// The ring gives a pass continuity with the passes before it — what they were
/// given and what they concluded — not a replay of them. A Formation or
/// Maintenance pass can run for hundreds of turns and the pruned view keeps
/// every reasoning block, so two whole passes once put a pass's first request
/// over a 1M-token window, before compaction can act. A failed pass does not
/// rotate the ring, so every later pass failed the same way. The budget is in
/// bytes because `estimate_tokens` counts four characters per token, several
/// times too few for CJK text.
pub(super) const HISTORY_DOCUMENT_MAX_BYTES: usize = 64 * 1024;

const TRUNCATED_MARKER: &str = "…[truncated]";

/// A completed conversation as bounded `history_*` context.
///
/// Only visible text is kept: reasoning is the model's scratch work, and tool
/// rounds were already pruned from history. The opening input takes at most
/// half of [`HISTORY_DOCUMENT_MAX_BYTES`], the newest messages fill the rest
/// (the newest one truncated when it alone does not fit), and the document's
/// `omitted_messages` counts the messages between them that were left out.
/// Messages are measured as rendered, so escaping and per-message overhead
/// count against the budget too.
pub(super) fn history_document(conversation: &Conversation) -> Document {
    let mut messages: VecDeque<PrunedMessage> = conversation
        .messages
        .iter()
        .filter_map(|value| Message::deserialize(value).ok())
        .filter_map(|mut message| {
            message.content.retain(
                |part| matches!(part, ContentPart::Text { text } if !text.trim().is_empty()),
            );
            if message.content.is_empty() {
                return None;
            }
            // Text alone is kept whole by pruning, without a pruning notice.
            PrunedMessage::try_from(message)
        })
        .collect();

    let mut budget = HISTORY_DOCUMENT_MAX_BYTES;
    let mut kept = Vec::new();
    if let Some(mut input) = messages.pop_front() {
        truncate_text(&mut input.content, budget / 2);
        budget = budget.saturating_sub(rendered_len(&input));
        kept.push(input);
    }
    let mut newest = Vec::new();
    while let Some(mut message) = messages.pop_back() {
        let mut len = rendered_len(&message);
        if len > budget {
            if !newest.is_empty() {
                messages.push_back(message);
                break;
            }
            // The newest message is the pass's conclusion: keep its head.
            truncate_text(&mut message.content, budget);
            len = rendered_len(&message);
        }
        budget = budget.saturating_sub(len);
        newest.push(message);
    }
    kept.extend(newest.into_iter().rev());

    // The stored conversation's metadata, with the kept messages as content.
    let mut doc = Document::from(Conversation {
        _id: conversation._id,
        user: conversation.user,
        thread: conversation.thread,
        status: conversation.status.clone(),
        created_at: conversation.created_at,
        updated_at: conversation.updated_at,
        label: conversation.label.clone(),
        ..Default::default()
    });
    doc.content = serde_json::to_value(kept).unwrap_or_default();
    if !messages.is_empty() {
        doc.metadata
            .insert("omitted_messages".to_string(), messages.len().into());
    }
    doc
}

/// What a message adds to the rendered document, its separating comma included.
fn rendered_len(message: &PrunedMessage) -> usize {
    serde_json::to_vec(message).map_or(0, |bytes| bytes.len() + 1)
}

/// Cuts text-only content to `max_bytes` of text, marking the cut.
fn truncate_text(content: &mut Vec<ContentPart>, max_bytes: usize) {
    let mut remaining = max_bytes;
    let mut keep = content.len();
    for (index, part) in content.iter_mut().enumerate() {
        let ContentPart::Text { text } = part else {
            continue;
        };
        if text.len() <= remaining {
            remaining -= text.len();
            continue;
        }
        anda_engine::truncate_utf8_to_max_bytes(text, remaining);
        text.push_str(TRUNCATED_MARKER);
        keep = index + 1;
        break;
    }
    content.truncate(keep);
}

pub(super) fn push_completed_history(
    history: &RwLock<VecDeque<Document>>,
    conversation: &Conversation,
    max_len: usize,
) {
    if conversation.status != ConversationStatus::Completed || max_len == 0 {
        return;
    }

    let doc = history_document(conversation);
    let mut history = history.write();
    history.push_back(doc);
    let len = history.len();
    if len > max_len {
        history.drain(0..(len - max_len));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HISTORY_DOCUMENT_MAX_BYTES, RunnerHistory, TRUNCATED_MARKER, history_document,
        push_completed_history, runner_history_is_complete,
    };
    use anda_core::{AgentOutput, Message};
    use anda_engine::memory::{Conversation, ConversationStatus};
    use parking_lot::RwLock;
    use serde_json::json;
    use std::collections::VecDeque;

    /// What a long pass leaves in its conversation: a large input, then
    /// hundreds of turns of reasoning, short text and pruned tool rounds.
    fn long_pass(id: u64, turns: usize) -> Conversation {
        let mut messages = vec![json!(Message {
            role: "user".to_string(),
            content: vec![format!("INPUT_HEAD {}", "记".repeat(50_000)).into()],
            ..Default::default()
        })];
        for turn in 0..turns {
            messages.push(json!({"role": "assistant", "content": [
                {"type": "Reasoning", "text": "REASONING ".repeat(400)},
                {"type": "Text", "text": format!("step {turn} {}", "y".repeat(500))},
                {"type": "Text", "text": "  "},
                {"type": "ToolCall", "name": "execute_kip", "args": {"command": "FIND"}, "callId": format!("c{turn}")},
            ]}));
            messages.push(json!({"role": "tool", "content": [
                {"type": "ToolOutput", "name": "execute_kip", "output": {"rows": "z".repeat(2_000)}, "callId": format!("c{turn}")},
            ]}));
        }
        messages.push(json!(Message {
            role: "assistant".to_string(),
            content: vec!["CONCLUSION".to_string().into()],
            ..Default::default()
        }));
        Conversation {
            _id: id,
            status: ConversationStatus::Completed,
            label: Some("formation".to_string()),
            messages,
            ..Default::default()
        }
    }

    #[test]
    fn compacted_runner_history_is_not_a_complete_read_trace() {
        let message = |role: &str| Message {
            role: role.to_string(),
            content: vec!["x".to_string().into()],
            ..Default::default()
        };
        assert!(runner_history_is_complete(&[
            message("user"),
            message("assistant")
        ]));
        // A handoff restarts the runner from an assistant summary.
        assert!(!runner_history_is_complete(&[
            message("assistant"),
            message("tool")
        ]));
        assert!(!runner_history_is_complete(&[]));
    }

    #[test]
    fn history_document_keeps_the_input_and_conclusion_within_its_budget() {
        let conversation = long_pass(7, 200);
        assert!(serde_json::to_string(&conversation.messages).unwrap().len() > 1_000_000);

        let doc = history_document(&conversation);
        let rendered = doc.to_string();
        assert!(
            rendered.len() <= HISTORY_DOCUMENT_MAX_BYTES + 1024,
            "{} bytes",
            rendered.len()
        );
        assert!(rendered.contains("INPUT_HEAD") && rendered.contains(TRUNCATED_MARKER));
        assert!(rendered.contains("CONCLUSION") && rendered.contains("step 199"));
        assert!(!rendered.contains("REASONING") && !rendered.contains("zzzz"));
        assert!(!rendered.contains(r#""text":"  ""#));
        assert_eq!(doc.metadata["_id"], 7);
        // The input, 200 step texts and the conclusion; tool rounds hold no text.
        let kept = doc.content.as_array().unwrap().len() as u64;
        assert_eq!(
            kept + doc.metadata["omitted_messages"].as_u64().unwrap(),
            202
        );

        // A newest message that alone exceeds the budget keeps its head.
        let mut conversation = long_pass(8, 0);
        conversation.messages.push(json!(Message {
            role: "assistant".to_string(),
            content: vec![format!("FINAL_HEAD {}", "w".repeat(100_000)).into()],
            ..Default::default()
        }));
        let rendered = history_document(&conversation).to_string();
        assert!(rendered.len() <= HISTORY_DOCUMENT_MAX_BYTES + 1024);
        assert!(rendered.contains("FINAL_HEAD") && rendered.contains("INPUT_HEAD"));
        assert!(!rendered.contains("CONCLUSION"));
    }

    #[test]
    fn history_document_measures_messages_as_they_render() {
        // Model adapters stamp every message, and the document renders the
        // stamp as an RFC 3339 string: a pass of many short turns must still
        // stay within the budget.
        let mut conversation = long_pass(9, 0);
        conversation.messages.truncate(1);
        for turn in 0..1_000 {
            conversation.messages.push(json!(Message {
                role: "assistant".to_string(),
                content: vec![format!("step {turn}").into()],
                timestamp: Some(1_760_000_000_000 + turn),
                ..Default::default()
            }));
        }
        let doc = history_document(&conversation);
        let rendered = doc.to_string();
        assert!(
            rendered.len() <= HISTORY_DOCUMENT_MAX_BYTES + 1024,
            "{} bytes",
            rendered.len()
        );
        assert!(rendered.contains("step 999") && rendered.contains(r#""timestamp":"20"#));
        assert!(doc.metadata["omitted_messages"].as_u64().unwrap() > 0);
    }

    #[test]
    fn push_completed_history_keeps_a_bounded_document() {
        let history = RwLock::new(VecDeque::new());
        push_completed_history(&history, &long_pass(1, 300), 2);
        push_completed_history(&history, &long_pass(2, 300), 2);
        let history = history.read();
        assert_eq!(history.len(), 2);
        for doc in history.iter() {
            assert!(doc.to_string().len() <= HISTORY_DOCUMENT_MAX_BYTES + 1024);
        }
    }

    #[test]
    fn push_completed_history_ignores_working_conversations_and_caps_length() {
        let history = RwLock::new(VecDeque::new());
        let mut conversation = Conversation {
            _id: 1,
            status: ConversationStatus::Working,
            ..Default::default()
        };

        push_completed_history(&history, &conversation, 2);
        assert!(history.read().is_empty());

        conversation.status = ConversationStatus::Completed;
        push_completed_history(&history, &conversation, 2);

        conversation._id = 2;
        push_completed_history(&history, &conversation, 2);

        conversation._id = 3;
        push_completed_history(&history, &conversation, 2);

        assert_eq!(history.read().len(), 2);
    }

    #[test]
    fn append_runner_history_appends_after_runner_reset_without_clearing() {
        let mut conversation = Conversation::default();
        let mut history = RunnerHistory::default();
        conversation.messages.push(json!("original input"));

        let mut output = AgentOutput::default();
        output.chat_history.push(Message {
            role: "assistant".into(),
            content: vec!["first runner draft".to_string().into()],
            ..Default::default()
        });
        history.append(&mut conversation, &mut output);
        history.append(&mut conversation, &mut output);
        assert_eq!(conversation.messages.len(), 1);

        history.appended = 0;
        output.chat_history[0].content = vec!["compacted runner summary".to_string().into()];
        history.append(&mut conversation, &mut output);

        let messages = serde_json::to_string(&conversation.messages).unwrap();
        assert!(messages.contains("first runner draft"));
        assert!(messages.contains("compacted runner summary"));
        assert!(!messages.contains("original input"));
    }
}
